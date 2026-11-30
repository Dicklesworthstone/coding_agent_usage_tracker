//! Status page fetching.
//!
//! Fetches provider status from statuspage.io endpoints.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::Client;
use serde::Deserialize;
use tokio::sync::Mutex;

use super::models::{StatusIndicator, StatusPayload};
use crate::error::{CautError, Result};

/// Default timeout for status fetches.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);
const STATUS_TTL: Duration = Duration::from_secs(60);

type PageCache = Arc<Mutex<Option<(Instant, StatusPayload)>>>;

/// Response from statuspage.io API.
#[derive(Debug, Deserialize)]
struct StatuspageResponse {
    status: StatuspageStatus,
    page: StatuspagePage,
}

#[derive(Debug, Deserialize)]
struct StatuspageStatus {
    indicator: String,
    description: String,
}

#[derive(Debug, Deserialize)]
struct StatuspagePage {
    url: String,
    updated_at: Option<DateTime<Utc>>,
}

/// Fetcher for provider status pages.
pub struct StatusFetcher {
    client: Client,
    pages: Mutex<HashMap<String, PageCache>>,
}

impl StatusFetcher {
    /// Create a new status fetcher.
    ///
    /// # Panics
    /// Panics if the HTTP client fails to build (invalid TLS configuration).
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: Client::builder()
                .timeout(STATUS_TIMEOUT)
                .build()
                .expect("Failed to build HTTP client"),
            pages: Mutex::new(HashMap::new()),
        }
    }

    /// Fetch each requested feed once. Concurrent callers share the in-flight
    /// lookup for a page, while unrelated pages can refresh independently.
    pub(crate) async fn fetch_many<'a>(
        &self,
        urls: HashSet<&'a str>,
    ) -> HashMap<&'a str, StatusPayload> {
        futures::future::join_all(urls.into_iter().map(|url| async move {
            let page = self
                .pages
                .lock()
                .await
                .entry(url.to_owned())
                .or_default()
                .clone();
            let mut cached = page.lock().await;
            if let Some((fetched_at, status)) = &*cached
                && fetched_at.elapsed() < STATUS_TTL
            {
                return (url, status.clone());
            }
            let status = self.fetch(url).await.unwrap_or_else(|error| StatusPayload {
                indicator: StatusIndicator::Unknown,
                description: Some(error.to_string()),
                updated_at: None,
                url: url.to_owned(),
            });
            *cached = Some((Instant::now(), status.clone()));
            (url, status)
        }))
        .await
        .into_iter()
        .collect()
    }

    /// Fetch status from a statuspage.io-compatible URL.
    ///
    /// # Errors
    /// Returns an error if the HTTP request fails due to network issues or timeout.
    pub async fn fetch(&self, base_url: &str) -> Result<StatusPayload> {
        let api_url = format!("{}/api/v2/status.json", base_url.trim_end_matches('/'));

        let response = self.client.get(&api_url).send().await.map_err(|e| {
            if e.is_timeout() {
                CautError::Timeout(STATUS_TIMEOUT.as_secs())
            } else {
                CautError::Network(e.to_string())
            }
        })?;

        if !response.status().is_success() {
            return Ok(StatusPayload {
                indicator: StatusIndicator::Unknown,
                description: Some(format!("HTTP {}", response.status())),
                updated_at: None,
                url: base_url.to_string(),
            });
        }

        let data: StatuspageResponse = response
            .json()
            .await
            .map_err(|e| CautError::ParseResponse(e.to_string()))?;

        Ok(StatusPayload {
            indicator: StatusIndicator::from_statuspage(&data.status.indicator),
            description: Some(data.status.description),
            updated_at: data.page.updated_at,
            url: data.page.url,
        })
    }
}

impl Default for StatusFetcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn concurrent_polls_share_a_page_until_its_ttl_expires() {
        let server = MockServer::start().await;
        let url = server.uri();
        let feed = serde_json::json!({
            "page": {"url": url},
            "status": {"indicator": "major", "description": "Elevated error rate"}
        });
        Mock::given(path("/api/v2/status.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(feed))
            .expect(2)
            .mount(&server)
            .await;
        let fetcher = StatusFetcher::new();
        let urls = HashSet::from([url.as_str()]);
        let (first, second) = tokio::join!(
            fetcher.fetch_many(urls.clone()),
            fetcher.fetch_many(urls.clone())
        );
        for status in [&first, &second] {
            assert_eq!(status[url.as_str()].indicator, StatusIndicator::Major);
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        let page = fetcher.pages.lock().await[&url].clone();
        page.lock().await.as_mut().unwrap().0 = Instant::now() - STATUS_TTL;
        assert_eq!(
            fetcher.fetch_many(urls).await[url.as_str()].indicator,
            StatusIndicator::Major
        );
    }

    #[tokio::test]
    async fn malformed_status_feed_reports_unknown_with_the_page_url() {
        let server = MockServer::start().await;
        let url = server.uri();
        Mock::given(path("/api/v2/status.json"))
            .respond_with(ResponseTemplate::new(200).set_body_string("invalid json"))
            .mount(&server)
            .await;
        let statuses = StatusFetcher::new()
            .fetch_many(HashSet::from([url.as_str()]))
            .await;
        let status = &statuses[url.as_str()];
        assert_eq!(status.indicator, StatusIndicator::Unknown);
        assert!(status.description.is_some());
        assert_eq!(status.url, url);
    }
}
