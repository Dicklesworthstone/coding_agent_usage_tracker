//! Query client for the background caut server.
//!
//! Implements `caut query` which connects to a running `caut serve`
//! instance and prints the response as JSON to stdout.

use crate::cli::args::QueryArgs;
use crate::error::{CautError, Result};
use crate::storage::AppPaths;
use tokio::time::Duration;

/// Execute the `query` command: fetch data from a running caut server.
///
/// # Errors
/// Returns an error if the server is unreachable, the endpoint is invalid,
/// or the response cannot be read.
pub async fn execute(args: &QueryArgs, pretty: bool) -> Result<()> {
    let endpoint = normalize_endpoint(&args.endpoint);

    let authority = server_authority(args)?;
    let url = format!("http://{authority}{endpoint}");

    tracing::debug!(%url, "Querying caut server");

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .build()
        .map_err(|e| CautError::Config(format!("Failed to build HTTP client: {e}")))?;

    let response = client.get(&url).send().await.map_err(|e| {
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
    let body = response
        .text()
        .await
        .map_err(|e| CautError::Config(format!("Failed to read response body: {e}")))?;

    if !status.is_success() {
        return Err(CautError::Config(format!(
            "Server returned {status}: {body}"
        )));
    }

    // Pretty-print if requested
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
    let e = endpoint.trim().to_lowercase();
    if e.starts_with('/') {
        e
    } else {
        format!("/{e}")
    }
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
    }
}
