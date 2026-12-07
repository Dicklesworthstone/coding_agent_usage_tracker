//! Query client for the background caut server.
//!
//! Implements `caut query` which connects to a running `caut serve`
//! instance and prints the response as JSON to stdout.

use crate::cli::args::QueryArgs;
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use tokio::time::Duration;

const MONITOR_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_MONITOR_BYTES: usize = 1024 * 1024;

/// An optional local monitor connection. Discovery must prove that a process
/// owns the registration, and its address must resolve directly to loopback.
/// No credential or discovery value is included in diagnostics.
pub(crate) struct LocalMonitor {
    client: reqwest::Client,
    address: std::net::SocketAddr,
    authorization: Option<reqwest::header::HeaderValue>,
}

pub(crate) struct MonitorReply {
    pub status: reqwest::StatusCode,
    pub body: Vec<u8>,
    pub retry_after_seconds: Option<u64>,
}

impl LocalMonitor {
    pub(crate) fn discover() -> Result<Option<Self>> {
        let Some(address) = crate::cli::daemon::discover_address(None)? else {
            return Ok(None);
        };
        Self::connect(address, crate::cli::serve::load_api_token(None)?.as_deref())
    }

    fn connect(address: std::net::SocketAddr, token: Option<&str>) -> Result<Option<Self>> {
        if !address.ip().is_loopback() {
            return Ok(None);
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(MONITOR_TIMEOUT)
            .timeout(MONITOR_TIMEOUT)
            .user_agent(concat!(
                "coding_agent_usage_tracker/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|_| CautError::Config("Cannot initialize local monitor reads".into()))?;
        let authorization = token
            .map(|token| -> Result<_> {
                let mut header = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                    .map_err(|_| CautError::Config("Invalid API bearer token".into()))?;
                header.set_sensitive(true);
                Ok(header)
            })
            .transpose()?;
        Ok(Some(Self {
            client,
            address,
            authorization,
        }))
    }

    pub(crate) async fn usage(&self, provider: Provider) -> Result<MonitorReply> {
        self.get(&format!("/usage/{}", provider.cli_name())).await
    }

    pub(crate) async fn health(&self) -> Result<MonitorReply> {
        self.get("/health").await
    }

    async fn get(&self, endpoint: &str) -> Result<MonitorReply> {
        let mut request = self
            .client
            .get(format!("http://{}{endpoint}", self.address));
        if let Some(authorization) = &self.authorization {
            request = request.header(reqwest::header::AUTHORIZATION, authorization.clone());
        }
        let read =
            async {
                let mut response = request
                    .send()
                    .await
                    .map_err(|_| CautError::Config("Local monitor request failed".into()))?;
                let status = response.status();
                let retry_after_seconds = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(retry_after_seconds);
                let mut body = Vec::new();
                // Failure bodies can reflect request credentials. Never read or
                // forward them; status and a parsed retry delay are sufficient.
                if status.is_success() {
                    if response
                        .content_length()
                        .is_some_and(|size| size > MAX_MONITOR_BYTES as u64)
                    {
                        return Err(CautError::Config(
                            "Local monitor response exceeds 1 MiB".into(),
                        ));
                    }
                    while let Some(chunk) = response.chunk().await.map_err(|_| {
                        CautError::Config("Cannot read local monitor response".into())
                    })? {
                        if chunk.len() > MAX_MONITOR_BYTES.saturating_sub(body.len()) {
                            return Err(CautError::Config(
                                "Local monitor response exceeds 1 MiB".into(),
                            ));
                        }
                        body.extend_from_slice(&chunk);
                    }
                }
                Ok(MonitorReply {
                    status,
                    body,
                    retry_after_seconds,
                })
            };
        tokio::time::timeout(MONITOR_TIMEOUT, read)
            .await
            .map_err(|_| CautError::Config("Local monitor read timed out".into()))?
    }
}

fn retry_after_seconds(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok().or_else(|| {
        let at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        u64::try_from(
            (at.with_timezone(&chrono::Utc) - chrono::Utc::now())
                .num_seconds()
                .max(0),
        )
        .ok()
    })
}

/// Execute the `query` command: fetch data from a running caut server.
///
/// # Errors
/// Returns an error if the server is unreachable, the endpoint is invalid,
/// or the response cannot be read.
pub async fn execute(args: &QueryArgs, pretty: bool) -> Result<()> {
    if matches!(
        normalize_endpoint(&args.endpoint).split('?').next(),
        Some("/events" | "/api/v1/events")
    ) {
        use std::io::Write;
        let mut response = request_response(args, true).await?;
        let mut stdout = std::io::stdout();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| CautError::Config(format!("Event stream read failed: {e}")))?
        {
            if let Err(error) = stdout.write_all(&chunk).and_then(|()| stdout.flush()) {
                if error.kind() == std::io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(error.into());
            }
        }
        return Ok(());
    }
    let body = fetch_response(args).await?;

    if pretty {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
            let pretty_json = serde_json::to_string_pretty(&value).unwrap_or(body);
            println!("{pretty_json}");
        } else {
            println!("{body}");
        }
    } else {
        println!("{body}");
    }

    Ok(())
}

/// Read one daemon response without writing to the terminal. The dashboard
/// shares query's discovery, authentication and redirect policy.
pub(crate) async fn fetch_response(args: &QueryArgs) -> Result<String> {
    request_response(args, false)
        .await?
        .text()
        .await
        .map_err(|e| CautError::Config(format!("Failed to read response body: {e}")))
}

async fn request_response(args: &QueryArgs, streaming: bool) -> Result<reqwest::Response> {
    let endpoint = normalize_endpoint(&args.endpoint);

    let authority = server_authority(args)?;
    let url = format!("http://{authority}{endpoint}");

    tracing::debug!(%url, "Querying caut server");

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(args.timeout))
        // A query targets one monitor. Never forward its bearer token to a
        // redirect target, even when that target uses the same authority.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| CautError::Config(format!("Failed to build HTTP client: {e}")))?;

    let mut request = client.get(&url);
    if let Some(token) = crate::cli::serve::load_api_token(args.api_token_file.as_deref())? {
        let mut header = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| CautError::Config("Invalid API bearer token".into()))?;
        header.set_sensitive(true);
        request = request.header(reqwest::header::AUTHORIZATION, header);
    }
    let timeout = Duration::from_secs(args.timeout);
    if !streaming {
        request = request.timeout(timeout);
    }
    let response = tokio::time::timeout(timeout, request.send())
        .await
        .map_err(|_| {
            CautError::Config(format!("Timeout connecting to caut server at {authority}"))
        })?
        .map_err(|e| {
            if e.is_connect() {
                CautError::Config(format!(
                    "Cannot connect to caut server at {authority}. Is `caut serve` running?"
                ))
            } else if e.is_timeout() {
                CautError::Config(format!("Timeout connecting to caut server at {authority}"))
            } else {
                CautError::Config(format!("Request failed: {e}"))
            }
        })?;

    let status = response.status();
    if !status.is_success() {
        // A proxy or server may echo request credentials in its error body.
        // Report the endpoint and status without reflecting untrusted content.
        return Err(CautError::Config(format!(
            "Server at {authority} returned {status} for {endpoint}"
        )));
    }
    Ok(response)
}

/// Explicit network arguments select a direct connection. Otherwise prefer
/// the address actually bound by the local monitor, including ephemeral ports.
fn server_authority(args: &QueryArgs) -> Result<String> {
    if args.host.is_none() && args.port.is_none() {
        if let Some(addr) = crate::cli::daemon::discover_address(args.pid_file.as_deref())? {
            return Ok(addr.to_string());
        }
        if let Some(path) = &args.pid_file {
            return Err(CautError::Config(format!(
                "No running monitor at {}",
                path.display()
            )));
        }
    }
    let port = args.port.unwrap_or(19485);
    let host = args.host.as_deref().unwrap_or("127.0.0.1");
    Ok(host.parse::<std::net::IpAddr>().map_or_else(
        |_| format!("{host}:{port}"),
        |ip| std::net::SocketAddr::new(ip, port).to_string(),
    ))
}

/// Normalize the endpoint path (add leading slash if missing).
fn normalize_endpoint(endpoint: &str) -> String {
    let endpoint = endpoint.trim();
    let (path, query) = endpoint
        .split_once('?')
        .map_or((endpoint, None), |(path, query)| (path, Some(query)));
    let path = path.to_ascii_lowercase();
    let mut normalized = if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    };
    // Account selectors and opaque cursors are case-sensitive. Only route
    // names are normalized; preserve every encoded query byte verbatim.
    if let Some(query) = query {
        normalized.push('?');
        normalized.push_str(query);
    }
    normalized
}

/// Read the last published bind address, including stale discovery records.
#[must_use]
pub fn read_server_info() -> Option<(String, u16)> {
    let paths = AppPaths::new();
    let info_path = paths.data.join("caut-server.json");

    let content = std::fs::read_to_string(&info_path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&content).ok()?;

    let bind = value.get("bind")?.as_str()?.to_string();
    let port_u64 = value.get("port")?.as_u64()?;
    let port = u16::try_from(port_u64).ok()?;

    Some((bind, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn optional_monitor_requires_loopback_and_parses_only_valid_retry_delays() {
        for address in ["192.0.2.1:8080", "[2001:db8::1]:8080", "0.0.0.0:8080"] {
            assert!(
                LocalMonitor::connect(address.parse().unwrap(), Some("monitor-secret"))
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(retry_after_seconds("91"), Some(91));
        assert_eq!(retry_after_seconds(" 0 "), Some(0));
        assert_eq!(retry_after_seconds("-1"), None);
        assert_eq!(retry_after_seconds("monitor-secret"), None);
        let future = (chrono::Utc::now() + chrono::Duration::seconds(120)).to_rfc2822();
        assert!(retry_after_seconds(&future).is_some_and(|seconds| (118..=120).contains(&seconds)));
    }

    #[tokio::test]
    async fn optional_monitor_bounds_reads_and_preserves_throttling_without_secret_bodies() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let monitor = LocalMonitor::connect(*server.address(), Some("monitor-secret"))
            .unwrap()
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/usage/zai"))
            .and(header("authorization", "Bearer monitor-secret"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/redirect-target", server.uri()))
                    .set_body_string("monitor-secret"),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/redirect-target"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let redirect = monitor.usage(Provider::Zai).await.unwrap();
        assert_eq!(redirect.status, reqwest::StatusCode::FOUND);
        assert_eq!(redirect.body, [] as [u8; 0]);
        server.verify().await;

        server.reset().await;
        Mock::given(path("/usage/zai"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("Retry-After", "91")
                    .set_body_string("monitor-secret"),
            )
            .mount(&server)
            .await;
        let limited = monitor.usage(Provider::Zai).await.unwrap();
        assert_eq!(limited.status, reqwest::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(limited.retry_after_seconds, Some(91));
        assert_eq!(limited.body, [] as [u8; 0]);

        server.reset().await;
        Mock::given(path("/usage/zai"))
            .respond_with(
                ResponseTemplate::new(200).set_body_string("x".repeat(MAX_MONITOR_BYTES + 1)),
            )
            .mount(&server)
            .await;
        let oversized = monitor
            .usage(Provider::Zai)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(oversized.contains("1 MiB"));
        assert!(!oversized.contains("monitor-secret"));

        server.reset().await;
        Mock::given(path("/usage/zai"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let timeout = monitor
            .usage(Provider::Zai)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(!timeout.contains("monitor-secret"));
    }

    #[test]
    fn query_discovers_live_wildcard_and_honors_direct_connection() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("monitor.json");
        let args = QueryArgs::parse_from(["query", "--pid-file", path.to_str().unwrap()]);
        assert!(server_authority(&args).is_err());
        let _owner =
            crate::cli::daemon::Registration::publish(Some(&path), "[::]:4321".parse().unwrap())
                .unwrap();
        assert_eq!(server_authority(&args).unwrap(), "[::1]:4321");
        let direct = QueryArgs::parse_from(["query", "--host", "::1"]);
        assert_eq!(server_authority(&direct).unwrap(), "[::1]:19485");
        let direct = QueryArgs::parse_from(["query", "--port", "9876"]);
        assert_eq!(server_authority(&direct).unwrap(), "127.0.0.1:9876");
    }

    #[test]
    fn normalize_endpoint_adds_slash() {
        assert_eq!(normalize_endpoint("usage"), "/usage");
        assert_eq!(normalize_endpoint("/usage"), "/usage");
        assert_eq!(normalize_endpoint("  health  "), "/health");
        assert_eq!(normalize_endpoint("/COST"), "/cost");
        assert_eq!(
            normalize_endpoint("HISTORY/CLAUDE?account=Work%2FTeam%2BOne&cursor=AbC_dEf"),
            "/history/claude?account=Work%2FTeam%2BOne&cursor=AbC_dEf"
        );
    }

    #[tokio::test]
    async fn authenticated_queries_do_not_follow_redirects_or_reflect_error_bodies() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/usage"))
            .and(header("authorization", "Bearer query-secret"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("Location", format!("{}/redirect-target", server.uri()))
                    .set_body_string("Authorization: Bearer query-secret; private diagnostic"),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/redirect-target"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;
        let temp = tempfile::tempdir().unwrap();
        let token_file = temp.path().join("api-token");
        std::fs::write(&token_file, "query-secret\n").unwrap();
        let mut args = QueryArgs::parse_from(["query", "usage"]);
        args.host = Some(server.address().ip().to_string());
        args.port = Some(server.address().port());
        args.api_token_file = Some(token_file);
        let error = execute(&args, false).await.unwrap_err().to_string();
        assert!(error.contains("302"));
        assert!(error.contains("/usage"));
        assert!(!error.contains("query-secret"));
        assert!(!error.contains("private diagnostic"));
        server.verify().await;
    }
}
