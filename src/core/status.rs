//! Status page fetching.
//!
//! Fetches provider status from Statuspage and Google Cloud Service Health.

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
pub(crate) const STATUS_TTL: Duration = Duration::from_secs(60);

pub(crate) const GEMINI_STATUS_PAGE: &str =
    "https://status.cloud.google.com/products/deUeOEPYanfJ9w8cpyBJ/history";
pub(crate) const VERTEX_STATUS_PAGE: &str = "https://status.cloud.google.com";
const GOOGLE_INCIDENTS: &str = "https://status.cloud.google.com/incidents.json";

// Stable product IDs from https://status.cloud.google.com/products.json.
const CODE_ASSIST: &str = "deUeOEPYanfJ9w8cpyBJ";
const VERTEX_GEMINI: &str = "Z0FZJAMvEB4j3NbCJs6B";
const VERTEX_INFERENCE: &str = "sdXM79fz1FS6ekNpu37K";

type PageCache = Arc<Mutex<Option<(Instant, FeedStatus)>>>;

enum FeedStatus {
    Page(StatusPayload),
    Google {
        gemini: StatusPayload,
        vertex: StatusPayload,
    },
    Unavailable(String),
}

impl FeedStatus {
    fn for_page(&self, page: &str) -> StatusPayload {
        match self {
            Self::Page(status) => status.clone(),
            Self::Google { gemini, vertex } => {
                if page == GEMINI_STATUS_PAGE {
                    gemini.clone()
                } else {
                    vertex.clone()
                }
            }
            Self::Unavailable(reason) => StatusPayload {
                indicator: StatusIndicator::Unknown,
                description: Some(reason.clone()),
                updated_at: None,
                url: page.to_string(),
            },
        }
    }
}

fn feed_key(page: &str) -> &str {
    match page {
        GEMINI_STATUS_PAGE | VERTEX_STATUS_PAGE => GOOGLE_INCIDENTS,
        _ => page,
    }
}

#[derive(Deserialize)]
struct GoogleIncident {
    external_desc: String,
    modified: DateTime<Utc>,
    end: Option<DateTime<Utc>>,
    most_recent_update: Option<GoogleUpdate>,
    status_impact: Option<String>,
    severity: Option<String>,
    #[serde(default)]
    affected_products: Vec<GoogleProduct>,
    service_key: Option<String>,
}

#[derive(Deserialize)]
struct GoogleProduct {
    id: String,
}

#[derive(Deserialize)]
struct GoogleUpdate {
    status: Option<String>,
}

impl GoogleIncident {
    fn affects(&self, products: &[&str]) -> bool {
        if self.affected_products.is_empty() {
            return self
                .service_key
                .as_deref()
                .is_some_and(|id| products.contains(&id));
        }
        self.affected_products
            .iter()
            .any(|p| products.contains(&p.id.as_str()))
    }

    fn impact(&self) -> Option<(u8, StatusIndicator)> {
        if self.end.is_some() {
            return None;
        }
        let current = self
            .most_recent_update
            .as_ref()
            .and_then(|update| update.status.as_deref());
        match current.or(self.status_impact.as_deref()) {
            Some("AVAILABLE") => None,
            Some("SERVICE_OUTAGE") => Some((3, StatusIndicator::Major)),
            Some("SERVICE_DISRUPTION") => Some((2, StatusIndicator::Minor)),
            Some("SERVICE_INFORMATION") => Some((0, StatusIndicator::None)),
            _ => Some(match self.severity.as_deref() {
                Some("high") => (3, StatusIndicator::Major),
                Some("medium") => (2, StatusIndicator::Minor),
                _ => (1, StatusIndicator::Unknown),
            }),
        }
    }
}

fn google_status(incidents: &[GoogleIncident], products: &[&str], page: &str) -> StatusPayload {
    let incident = incidents
        .iter()
        .filter(|incident| incident.affects(products))
        .filter_map(|incident| {
            incident
                .impact()
                .map(|(rank, status)| (rank, status, incident))
        })
        .max_by_key(|(rank, _, incident)| (*rank, incident.modified));
    let (indicator, description, updated_at) = incident.map_or_else(
        || {
            (
                StatusIndicator::None,
                "No active incidents reported".to_string(),
                None,
            )
        },
        |(_, indicator, incident)| {
            (
                indicator,
                incident.external_desc.clone(),
                Some(incident.modified),
            )
        },
    );
    StatusPayload {
        indicator,
        description: Some(description),
        updated_at,
        url: page.to_string(),
    }
}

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
            let key = feed_key(url);
            let page = self
                .pages
                .lock()
                .await
                .entry(key.to_owned())
                .or_default()
                .clone();
            let mut cached = page.lock().await;
            if let Some((fetched_at, status)) = &*cached
                && fetched_at.elapsed() < STATUS_TTL
            {
                return (url, status.for_page(url));
            }
            let feed = self
                .fetch_feed(key)
                .await
                .unwrap_or_else(|error| FeedStatus::Unavailable(error.to_string()));
            let status = feed.for_page(url);
            *cached = Some((Instant::now(), feed));
            drop(cached);
            (url, status)
        }))
        .await
        .into_iter()
        .collect()
    }

    /// Fetch status from a provider's registered status page.
    ///
    /// # Errors
    /// Returns an error if the HTTP request fails due to network issues or timeout.
    pub async fn fetch(&self, base_url: &str) -> Result<StatusPayload> {
        Ok(self
            .fetch_feed(feed_key(base_url))
            .await?
            .for_page(base_url))
    }

    async fn fetch_feed(&self, key: &str) -> Result<FeedStatus> {
        let api_url = if key == GOOGLE_INCIDENTS {
            key.to_string()
        } else {
            format!("{}/api/v2/status.json", key.trim_end_matches('/'))
        };

        let response = self.client.get(&api_url).send().await.map_err(|e| {
            if e.is_timeout() {
                CautError::Timeout(STATUS_TIMEOUT.as_secs())
            } else {
                CautError::Network(e.to_string())
            }
        })?;

        if !response.status().is_success() {
            return Ok(FeedStatus::Unavailable(format!(
                "HTTP {}",
                response.status()
            )));
        }

        if key == GOOGLE_INCIDENTS {
            let incidents: Vec<GoogleIncident> = response
                .json()
                .await
                .map_err(|e| CautError::ParseResponse(e.to_string()))?;
            return Ok(FeedStatus::Google {
                gemini: google_status(&incidents, &[CODE_ASSIST], GEMINI_STATUS_PAGE),
                vertex: google_status(
                    &incidents,
                    &[VERTEX_GEMINI, VERTEX_INFERENCE],
                    VERTEX_STATUS_PAGE,
                ),
            });
        }

        let data: StatuspageResponse = response
            .json()
            .await
            .map_err(|e| CautError::ParseResponse(e.to_string()))?;

        Ok(FeedStatus::Page(StatusPayload {
            indicator: StatusIndicator::from_statuspage(&data.status.indicator),
            description: Some(data.status.description),
            updated_at: data.page.updated_at,
            url: data.page.url,
        }))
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
        page.lock().await.as_mut().unwrap().0 = Instant::now().checked_sub(STATUS_TTL).unwrap();
        assert_eq!(
            fetcher.fetch_many(urls).await[url.as_str()].indicator,
            StatusIndicator::Major
        );
    }

    #[test]
    fn google_incidents_use_product_ids_latest_status_and_worst_current_impact() {
        let incident = |id: &str, status: &str, modified: &str| {
            serde_json::json!({
                "external_desc": status,
                "affected_products": [{"id": id, "title": "Renamed product"}],
                "most_recent_update": {"status": status},
                "status_impact": "SERVICE_OUTAGE",
                "modified": modified,
            })
        };
        let early = "2026-11-21T01:00:00Z";
        let late = "2026-11-21T02:00:00Z";
        let mut resolved = incident(CODE_ASSIST, "SERVICE_OUTAGE", late);
        resolved["end"] = serde_json::json!(late);
        let records: Vec<GoogleIncident> = serde_json::from_value(serde_json::json!([
            incident(CODE_ASSIST, "SERVICE_DISRUPTION", early),
            resolved,
            incident(CODE_ASSIST, "AVAILABLE", late),
            incident(VERTEX_GEMINI, "SERVICE_OUTAGE", early),
            incident(VERTEX_INFERENCE, "SERVICE_DISRUPTION", late),
            incident("another-product", "SERVICE_OUTAGE", late),
        ]))
        .unwrap();
        let gemini = google_status(&records, &[CODE_ASSIST], GEMINI_STATUS_PAGE);
        assert_eq!(gemini.indicator, StatusIndicator::Minor);
        assert_eq!(gemini.description.as_deref(), Some("SERVICE_DISRUPTION"));
        let vertex = google_status(
            &records,
            &[VERTEX_GEMINI, VERTEX_INFERENCE],
            VERTEX_STATUS_PAGE,
        );
        assert_eq!(vertex.indicator, StatusIndicator::Major);
        assert_eq!(vertex.updated_at, Some(early.parse().unwrap()));
        assert_eq!(feed_key(GEMINI_STATUS_PAGE), feed_key(VERTEX_STATUS_PAGE));
    }

    #[test]
    fn google_no_incident_differs_from_unrecognized_active_impact() {
        let cleared = google_status(&[], &[CODE_ASSIST], GEMINI_STATUS_PAGE);
        assert_eq!(cleared.indicator, StatusIndicator::None);
        let record: GoogleIncident = serde_json::from_value(serde_json::json!({
            "external_desc": "Provider is investigating",
            "modified": "2026-11-22T01:00:00Z",
            "service_key": CODE_ASSIST,
            "status_impact": "NEW_IMPACT"
        }))
        .unwrap();
        let status = google_status(&[record], &[CODE_ASSIST], GEMINI_STATUS_PAGE);
        assert_eq!(status.indicator, StatusIndicator::Unknown);
        assert_eq!(
            status.description.as_deref(),
            Some("Provider is investigating")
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
