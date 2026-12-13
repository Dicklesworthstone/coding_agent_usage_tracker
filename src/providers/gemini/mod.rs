//! Gemini CLI / Google Code Assist quota monitoring.
//!
//! Reads the credentials Gemini CLI already owns and queries Code Assist's
//! `loadCodeAssist` and `retrieveUserQuota` methods. Quotas are model-specific,
//! so every bucket is retained and the Pro / Flash / Flash Lite summaries use
//! the most constrained bucket in each family. API-key inference quotas are a
//! different service and are not inferred from these OAuth quotas.
//!
//! Wire contracts: google-gemini/gemini-cli, `packages/core/src/code_assist/`
//! (`types.ts`, `server.ts`, `oauth2.ts`) and `utils/paths.ts`.

mod profile;

pub use profile::GeminiProfile;

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::SystemTime;

use base64::Engine as _;
use chrono::{DateTime, Utc};
use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{
    CreditBalance, ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot,
};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

const API_BASE: &str = "https://cloudcode-pa.googleapis.com";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REFRESH_MARGIN_MS: i64 = 60_000;

const TOKEN_ENV_VARS: &[&str] = &["GEMINI_ACCESS_TOKEN", "GOOGLE_CLOUD_ACCESS_TOKEN"];

// Deliberately no Debug implementation: credentials must never enter diagnostics.
#[derive(Clone, Default, Deserialize)]
struct Credentials {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expiry_date: Option<i64>,
    client_id: Option<String>,
    client_secret: Option<String>,
    #[serde(rename = "type")]
    credential_type: Option<String>,
    #[serde(alias = "client_email")]
    email: Option<String>,
    id_token: Option<String>,
    quota_project_id: Option<String>,
    project_id: Option<String>,
}

impl Credentials {
    fn parse(content: &str) -> Result<Self> {
        let mut credentials: Self = serde_json::from_str(content).map_err(|_| {
            invalid_credentials("invalid OAuth credentials JSON; sign in again with `gemini`")
        })?;
        if credentials
            .credential_type
            .as_deref()
            .is_some_and(|kind| kind != "authorized_user")
        {
            return Err(invalid_credentials(
                "Code Assist requires user OAuth credentials, not a service-account key",
            ));
        }
        credentials.access_token = nonempty(credentials.access_token);
        credentials.refresh_token = nonempty(credentials.refresh_token);
        credentials.client_id = nonempty(credentials.client_id);
        credentials.client_secret = nonempty(credentials.client_secret);
        credentials.email = nonempty(credentials.email).or_else(|| {
            let payload = credentials.id_token.as_deref()?.split('.').nth(1)?;
            let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload.trim_end_matches('='))
                .ok()?;
            let claims: Value = serde_json::from_slice(&bytes).ok()?;
            nonempty(claims.get("email")?.as_str().map(str::to_owned))
        });
        credentials.quota_project_id = nonempty(credentials.quota_project_id);
        credentials.project_id = nonempty(credentials.project_id);
        if credentials.access_token.is_none() && credentials.refresh_token.is_none() {
            return Err(invalid_credentials(
                "OAuth credentials contain neither an access token nor a refresh token",
            ));
        }
        Ok(credentials)
    }

    fn from_token(token: &str) -> Result<Self> {
        if token.trim_start().starts_with('{') {
            return Self::parse(token);
        }
        let token = common::strip_bearer(token);
        if token.is_empty() || token.starts_with("AIza") {
            return Err(invalid_credentials(
                "Gemini Code Assist quota requires an OAuth access token; Gemini API keys do not expose this quota",
            ));
        }
        Ok(Self {
            access_token: Some(token.to_owned()),
            ..Self::default()
        })
    }

    fn has_fresh_access_token(&self, now_ms: i64) -> bool {
        self.access_token.is_some()
            && self
                .expiry_date
                .is_none_or(|expiry| expiry > now_ms.saturating_add(REFRESH_MARGIN_MS))
    }

    fn has_valid_access_token(&self, now_ms: i64) -> bool {
        self.access_token.is_some() && self.expiry_date.is_none_or(|expiry| expiry > now_ms)
    }

    fn project(&self) -> Option<String> {
        self.project_id
            .clone()
            .or_else(|| self.quota_project_id.clone())
    }
}

fn nonempty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn invalid_credentials(reason: impl Into<String>) -> CautError {
    CautError::AuthInvalid {
        provider: Provider::Gemini.cli_name().to_owned(),
        reason: reason.into(),
    }
}

/// Gemini CLI's OAuth credential path. `GEMINI_CLI_HOME` overrides its home
/// directory, so `.gemini` is still appended, exactly as Gemini CLI does.
#[must_use]
pub(crate) fn credential_path() -> Option<PathBuf> {
    common::dir_from_env_or_home("GEMINI_CLI_HOME", "")
        .map(|home| home.join(".gemini").join("oauth_creds.json"))
}

pub(crate) fn credential_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = credential_path().into_iter().collect();
    if let Some(path) = common::env_secret(&["GOOGLE_APPLICATION_CREDENTIALS"]) {
        paths.push(PathBuf::from(path));
    }
    paths
}

fn credentials_for(ctx: &FetchContext) -> Result<Credentials> {
    let mut credentials = load_credentials(ctx)?;
    resolve_client_metadata(&mut credentials);
    // Named accounts may bind their own Code Assist project. A process-wide
    // project still configures the native login or an unscoped saved token.
    if ctx.gemini_profile.is_none()
        && (ctx.account_token().is_none() || credentials.project().is_none())
        && let Some(project) =
            common::env_secret(&["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_PROJECT_ID"])
    {
        credentials.project_id = Some(project);
    }
    Ok(credentials)
}

/// Refresh credentials belong to the client that issued them. Resolve that
/// client's metadata locally rather than embedding another application's
/// client identity in caut's source or release binary.
fn resolve_client_metadata(credentials: &mut Credentials) {
    if credentials.refresh_token.is_none() {
        return;
    }
    let env_id = common::env_secret(&["GEMINI_OAUTH_CLIENT_ID"]);
    let env_secret = common::env_secret(&["GEMINI_OAUTH_CLIENT_SECRET"]);
    if let Some(id) = credentials.client_id.as_deref() {
        if credentials.client_secret.is_none() && env_id.as_deref().is_none_or(|value| value == id)
        {
            credentials.client_secret = env_secret;
        }
        return;
    }
    if let Some(id) = env_id {
        credentials.client_id = Some(id);
        if credentials.client_secret.is_none() {
            credentials.client_secret = env_secret;
        }
        return;
    }
    // ADC credentials identify their own client. A malformed ADC file must
    // never borrow the installed Gemini CLI's unrelated client identity.
    if credentials.credential_type.is_some() {
        return;
    }
    if let Some(client) = installed_oauth_client() {
        credentials.client_id = Some(client.id);
        if credentials.client_secret.is_none() {
            credentials.client_secret = Some(client.secret);
        }
    }
}

#[derive(Clone)]
struct InstalledOAuthClient {
    id: String,
    secret: String,
}

struct CachedClientFile {
    modified: SystemTime,
    len: u64,
    client: Option<InstalledOAuthClient>,
}

static CLIENT_FILE_CACHE: OnceLock<StdMutex<HashMap<PathBuf, CachedClientFile>>> = OnceLock::new();

fn installed_oauth_client() -> Option<InstalledOAuthClient> {
    let executable = which::which("gemini").ok()?;
    installed_client_from_executable(&executable)
}

fn installed_client_from_executable(executable: &Path) -> Option<InstalledOAuthClient> {
    let executable = fs::canonicalize(executable).ok()?;
    // Unix npm links resolve directly to the package's declared executable.
    for directory in executable.ancestors().skip(1).take(6) {
        if let Some((package_root, entry)) = installed_cli_package(directory)
            && entry == executable
        {
            return installed_client_in_package(&package_root, &entry);
        }
    }
    // Windows npm launchers are regular files outside the package. Resolve
    // only the two known npm layouts; never execute or parse a launcher.
    let name = executable.file_name()?.to_str()?;
    if !["gemini", "gemini.cmd", "gemini.ps1"]
        .iter()
        .any(|expected| name.eq_ignore_ascii_case(expected))
    {
        return None;
    }
    let directory = executable.parent()?;
    let package_root = if directory.file_name().is_some_and(|name| name == ".bin")
        && directory
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "node_modules")
    {
        directory.parent()?.join("@google/gemini-cli")
    } else {
        directory.join("node_modules/@google/gemini-cli")
    };
    let (package_root, entry) = installed_cli_package(&package_root)?;
    installed_client_in_package(&package_root, &entry)
}

fn installed_cli_package(directory: &Path) -> Option<(PathBuf, PathBuf)> {
    let manifest = directory.join("package.json");
    if fs::metadata(&manifest).ok()?.len() > 1024 * 1024 {
        return None;
    }
    let package: Value = serde_json::from_str(&fs::read_to_string(manifest).ok()?).ok()?;
    if package["name"] != "@google/gemini-cli" {
        return None;
    }
    let bin = package["bin"]
        .as_str()
        .or_else(|| package["bin"]["gemini"].as_str())?;
    let relative = Path::new(bin);
    // npm manifest paths use forward slashes. Reject Windows prefixes and
    // traversal consistently on every host, including fixture-based tests.
    if bin.is_empty()
        || bin.contains('\\')
        || bin.contains(':')
        || !relative
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let package_root = fs::canonicalize(directory).ok()?;
    let entry = fs::canonicalize(package_root.join(relative)).ok()?;
    // An in-package symlink must not redirect discovery to an unrelated file.
    if !entry.starts_with(&package_root) || !entry.is_file() {
        return None;
    }
    Some((package_root, entry))
}

fn installed_client_in_package(
    package_root: &Path,
    executable: &Path,
) -> Option<InstalledOAuthClient> {
    let mut candidates = vec![
        executable.to_path_buf(),
        package_root.join("node_modules/@google/gemini-cli-core/dist/src/code_assist/oauth2.js"),
    ];
    if let Some(parent) = package_root.parent() {
        candidates.push(parent.join("gemini-cli-core/dist/src/code_assist/oauth2.js"));
        candidates.push(parent.join("core/dist/src/code_assist/oauth2.js"));
    }
    candidates
        .iter()
        .find_map(|path| read_installed_client(path))
}

fn read_installed_client(path: &Path) -> Option<InstalledOAuthClient> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
        return None;
    }
    let modified = metadata.modified().ok()?;
    let mut cache = CLIENT_FILE_CACHE
        .get_or_init(|| StdMutex::new(HashMap::new()))
        .lock()
        .ok()?;
    if let Some(cached) = cache.get(path)
        && cached.modified == modified
        && cached.len == metadata.len()
    {
        return cached.client.clone();
    }
    let source = fs::read_to_string(path).ok()?;
    let client = client_metadata_from_js(&source);
    cache.insert(
        path.to_path_buf(),
        CachedClientFile {
            modified,
            len: metadata.len(),
            client: client.clone(),
        },
    );
    client
}

fn client_metadata_from_js(source: &str) -> Option<InstalledOAuthClient> {
    // Only complete literal declarations with the upstream variable names
    // are accepted. Computed, minified/renamed or conflicting declarations
    // require explicit client configuration instead of guessing values.
    static DECLARATION: OnceLock<Regex> = OnceLock::new();
    let pattern = DECLARATION.get_or_init(|| {
        Regex::new(
            r#"(?m)^\s*(?:const|let|var)\s+(OAUTH_CLIENT_ID|OAUTH_CLIENT_SECRET)\s*=\s*(?:'([^'\\\r\n]+)'|"([^"\\\r\n]+)")\s*;"#,
        )
        .expect("literal OAuth declaration regex is valid")
    });
    let mut id: Option<String> = None;
    let mut secret: Option<String> = None;
    for declaration in pattern.captures_iter(source) {
        let value = declaration.get(2).or_else(|| declaration.get(3))?.as_str();
        let slot = if &declaration[1] == "OAUTH_CLIENT_ID" {
            &mut id
        } else {
            &mut secret
        };
        if slot.as_ref().is_some_and(|previous| previous != value) {
            return None;
        }
        *slot = Some(value.to_owned());
    }
    Some(InstalledOAuthClient {
        id: id?,
        secret: secret?,
    })
}

fn missing_refresh_client() -> CautError {
    invalid_credentials(
        "OAuth refresh client metadata is unavailable; sign in again with `gemini`, provide client_id/client_secret with the credentials, or set GEMINI_OAUTH_CLIENT_ID and GEMINI_OAUTH_CLIENT_SECRET for the client that issued the refresh token",
    )
}

fn load_credentials(ctx: &FetchContext) -> Result<Credentials> {
    ctx.validate_account_token(Provider::Gemini)?;
    // A selected account is an isolation boundary. Never borrow identity,
    // refresh tokens or quota data from the user's current local login.
    if let Some(token) = ctx.account_token() {
        return Credentials::from_token(token);
    }
    if let Some(token) = common::env_secret(TOKEN_ENV_VARS) {
        return Credentials::from_token(&token);
    }
    for path in credential_paths() {
        match fs::read_to_string(&path) {
            Ok(content) => {
                let mut credentials = Credentials::parse(&content)?;
                // Only Gemini CLI's own credentials may use its active-account
                // cache. An ADC file can belong to a completely different user.
                if Some(&path) == credential_path().as_ref() && credentials.email.is_none() {
                    credentials.email = read_cached_email(&path);
                }
                return Ok(credentials);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(CautError::Io(error)),
        }
    }
    Err(CautError::AuthNotConfigured {
        provider: Provider::Gemini.cli_name().to_owned(),
    })
}

fn read_cached_email(credentials_path: &std::path::Path) -> Option<String> {
    let path = credentials_path.parent()?.join("google_accounts.json");
    cached_email_from_json(&fs::read_to_string(path).ok()?)
        .ok()
        .flatten()
}

pub(crate) fn cached_email_from_json(content: &str) -> serde_json::Result<Option<String>> {
    let accounts: Value = serde_json::from_str(content)?;
    Ok(nonempty(
        accounts
            .get("active")
            .and_then(Value::as_str)
            .map(str::to_owned),
    ))
}

pub(crate) fn credential_email(content: &str) -> Result<Option<String>> {
    Ok(Credentials::parse(content)?.email)
}

pub(crate) fn uses_environment_token() -> bool {
    common::env_secret(TOKEN_ENV_VARS).is_some()
}

/// Validate discovered OAuth credentials without making a network request.
///
/// # Errors
/// Returns an authentication or I/O error for unusable credentials.
#[cfg(test)]
fn auth_summary() -> Result<&'static str> {
    auth_summary_for(&FetchContext::default())
}

pub(crate) fn auth_summary_for(ctx: &FetchContext) -> Result<&'static str> {
    let credentials = credentials_for(ctx)?;
    if credentials.has_valid_access_token(Utc::now().timestamp_millis()) {
        Ok(if credentials.expiry_date.is_some() {
            "Gemini OAuth access token found"
        } else {
            "Gemini OAuth access token found (expiry not recorded)"
        })
    } else if credentials.refresh_token.is_some() && credentials.client_id.is_some() {
        Ok("Gemini OAuth credentials found (token refresh available)")
    } else if credentials.refresh_token.is_some() {
        Err(missing_refresh_client())
    } else {
        Err(CautError::AuthExpired {
            provider: Provider::Gemini.cli_name().to_owned(),
        })
    }
}

/// Fingerprint exactly the credentials and identity used by a Gemini fetch.
///
/// Resolving through the fetcher's own path keeps offline observations isolated
/// across explicit accounts, environment overrides, local CLI logins and ADC
/// files. Only a digest leaves this module; credential material is never logged
/// or persisted by the cache. An unusable credential disables caching.
#[must_use]
pub(crate) fn credential_fingerprint(ctx: &FetchContext) -> Option<String> {
    let credentials = credentials_for(ctx).ok()?;
    let material = json!([
        ctx.gemini_profile,
        credentials.access_token,
        credentials.refresh_token,
        credentials.expiry_date,
        credentials.client_id,
        credentials.client_secret,
        credentials.credential_type,
        credentials.email,
        credentials.id_token,
        credentials.project(),
    ]);
    Some(hex::encode(Sha256::digest(material.to_string().as_bytes())))
}

/// Diagnose the same local/env/ADC credential the fetcher would actually use.
pub(crate) fn credential_health() -> crate::core::credential_health::CredentialHealth {
    credential_health_for(&FetchContext::default())
}

/// Diagnose the selected account's credential metadata without borrowing
/// another account's credentials. Refreshed access tokens remain in memory.
pub(crate) fn credential_health_for(
    ctx: &FetchContext,
) -> crate::core::credential_health::CredentialHealth {
    use crate::core::credential_health::{CredentialHealth, check_oauth_json};

    match credentials_for(ctx) {
        Ok(credentials) => check_oauth_json(
            &json!({
                "access_token": credentials.access_token,
                "refresh_token": credentials.client_id.as_ref().and(credentials.refresh_token.as_ref()),
                "expiry_date": credentials.expiry_date,
            })
            .to_string(),
        ),
        Err(CautError::AuthNotConfigured { .. }) => CredentialHealth::Missing,
        Err(error) => CredentialHealth::CheckFailed(error.to_string()),
    }
}

/// Create the fetch plan for Gemini.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Gemini,
        vec![FetchStrategy {
            id: "gemini-oauth",
            kind: FetchKind::OAuth,
            is_available: |ctx| {
                ctx.account_token().is_some()
                    || common::env_secret(TOKEN_ENV_VARS).is_some()
                    || credential_paths().iter().any(|path| path.exists())
            },
            should_fallback: |_| false,
        }],
    )
}

/// Run one strategy from [`fetch_plan`].
///
/// # Errors
/// Returns authentication, transport, API or malformed-quota errors.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != "gemini-oauth" {
        return Err(super::unknown_strategy(Provider::Gemini, strategy_id));
    }
    let credentials = credentials_for(ctx)?;
    let client = common::http_client()?;
    let api_base = ctx.api_base.as_deref().unwrap_or(API_BASE);
    fetch_with_credentials(&client, &credentials, api_base, TOKEN_URL).await
}

struct CachedToken {
    access_token: String,
    expires_at_ms: i64,
}

#[derive(Default)]
struct TokenState {
    cached: Option<CachedToken>,
    original_rejected: bool,
}

impl TokenState {
    fn reject(&mut self, token: &str, credentials: &Credentials) {
        self.original_rejected |= credentials.access_token.as_deref() == Some(token);
        if self
            .cached
            .as_ref()
            .is_some_and(|cached| cached.access_token == token)
        {
            self.cached = None;
        }
    }
}

type TokenSlot = Arc<Mutex<TokenState>>;
type RefreshCache = Mutex<HashMap<String, TokenSlot>>;

/// Refresh results stay in memory, scoped to the refresh credential and client.
/// This reuses tokens in watch/daemon mode without rewriting Gemini CLI's files
/// or racing an account switch performed by Gemini CLI itself.
static REFRESH_CACHE: OnceLock<RefreshCache> = OnceLock::new();

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
}

async fn refresh_slot(credentials: &Credentials, api_base: &str, token_url: &str) -> TokenSlot {
    let mut digest = Sha256::new();
    for value in [
        api_base,
        token_url,
        credentials.project_id.as_deref().unwrap_or_default(),
        credentials.quota_project_id.as_deref().unwrap_or_default(),
        credentials.client_id.as_deref().unwrap_or_default(),
        credentials.client_secret.as_deref().unwrap_or_default(),
        credentials.refresh_token.as_deref().unwrap_or_default(),
        credentials.access_token.as_deref().unwrap_or_default(),
    ] {
        digest.update(value.len().to_le_bytes());
        digest.update(value.as_bytes());
    }
    let key = hex::encode(digest.finalize());
    let mut slots = REFRESH_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .await;
    if slots.len() >= 256 && !slots.contains_key(&key) {
        slots.retain(|_, slot| Arc::strong_count(slot) > 1);
    }
    Arc::clone(slots.entry(key).or_default())
}

async fn access_token(
    client: &Client,
    credentials: &Credentials,
    token_url: &str,
    slot: &TokenSlot,
    rejected_token: Option<&str>,
) -> Result<(String, bool)> {
    // Only refreshes of the same account are serialized. Other accounts can
    // refresh concurrently through the normal multi-account fetch pipeline.
    let mut state = slot.lock().await;
    if let Some(rejected) = rejected_token {
        state.reject(rejected, credentials);
    }
    let now_ms = Utc::now().timestamp_millis();
    if let Some(token) = state.cached.as_ref()
        && token.expires_at_ms > now_ms.saturating_add(REFRESH_MARGIN_MS)
    {
        return Ok((token.access_token.clone(), false));
    }
    if rejected_token.is_none()
        && !state.original_rejected
        && (credentials.has_fresh_access_token(now_ms)
            || ((credentials.client_id.is_none() || credentials.refresh_token.is_none())
                && credentials.has_valid_access_token(now_ms)))
        && let Some(token) = &credentials.access_token
    {
        return Ok((token.clone(), false));
    }
    let refresh_token =
        credentials
            .refresh_token
            .as_deref()
            .ok_or_else(|| CautError::AuthExpired {
                provider: Provider::Gemini.cli_name().to_owned(),
            })?;
    let client_id = credentials
        .client_id
        .as_deref()
        .ok_or_else(missing_refresh_client)?;
    state.cached = None;
    let token = refresh_access_token(
        client,
        token_url,
        refresh_token,
        client_id,
        credentials.client_secret.as_deref(),
    )
    .await?;
    let access_token = token.access_token;
    if rejected_token == Some(access_token.as_str())
        || (state.original_rejected && credentials.access_token.as_ref() == Some(&access_token))
    {
        return Err(invalid_credentials(
            "OAuth refresh returned the token already rejected by Code Assist",
        ));
    }
    state.cached = Some(CachedToken {
        access_token: access_token.clone(),
        expires_at_ms: now_ms.saturating_add(token.expires_in.saturating_mul(1000)),
    });
    drop(state);
    Ok((access_token, true))
}

async fn refresh_access_token(
    client: &Client,
    token_url: &str,
    refresh_token: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<TokenResponse> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(secret) = client_secret {
        form.push(("client_secret", secret));
    }
    // Url's query serializer uses the same form-urlencoding rules, including
    // escaping '+' and '&' inside tokens. Reuse it without another dependency
    // or enabling reqwest's optional form serializer.
    let mut encoded = reqwest::Url::parse(token_url)
        .map_err(|_| CautError::Config("Invalid Gemini OAuth token endpoint".to_owned()))?;
    encoded.query_pairs_mut().clear().extend_pairs(form);
    let body = encoded.query().unwrap_or_default().to_owned();
    let response = client
        .post(token_url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .map_err(|error| common::map_send_error(Provider::Gemini, &error))?;
    let status = response.status();
    if let Some(error) = common::rate_limit_error(Provider::Gemini, &response) {
        return Err(error);
    }
    if !status.is_success() {
        // OAuth errors can echo supplied fields; never surface their bodies.
        return Err(if matches!(status.as_u16(), 400 | 401 | 403) {
            invalid_credentials(format!(
                "OAuth token refresh rejected (HTTP {status}); sign in again with `gemini`"
            ))
        } else {
            common::status_error(Provider::Gemini, status, "OAuth token refresh failed")
        });
    }
    let token: TokenResponse = response.json().await.map_err(|_| {
        CautError::ParseResponse("Gemini OAuth token refresh returned invalid JSON".to_owned())
    })?;
    if token.access_token.trim().is_empty() || token.expires_in <= 0 {
        return Err(invalid_credentials(
            "OAuth token refresh returned an empty or expired access token",
        ));
    }
    Ok(token)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CodeAssistResponse {
    cloudaicompanion_project: Option<String>,
    current_tier: Option<Tier>,
    paid_tier: Option<Tier>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tier {
    id: Option<String>,
    name: Option<String>,
    // An optional or unrecognized balance must not invalidate the quota response.
    #[serde(default)]
    available_credits: Value,
}

impl Tier {
    fn google_one_credits(&self) -> Option<CreditBalance> {
        let mut amounts = self
            .available_credits
            .as_array()?
            .iter()
            .filter(|entry| entry["creditType"] == "GOOGLE_ONE_AI")
            .map(|entry| entry["creditAmount"].as_str()?.parse::<u64>().ok());
        // Matching entries are components of one wallet. A malformed component
        // makes the total unknown rather than a partially reported balance.
        let first = amounts.next()??;
        let total = amounts.try_fold(first, |sum, amount| sum.checked_add(amount?))?;
        if total > 1 << 53 {
            return None;
        }
        #[allow(clippy::cast_precision_loss)] // integer range checked above
        let remaining = total as f64;
        Some(CreditBalance {
            scope: "Google One AI".to_owned(),
            remaining,
            currency_code: "credits".to_owned(),
        })
    }
}

#[derive(Deserialize)]
struct QuotaResponse {
    #[serde(default)]
    buckets: Vec<QuotaBucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaBucket {
    model_id: Option<String>,
    token_type: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

async fn fetch_with_credentials(
    client: &Client,
    credentials: &Credentials,
    api_base: &str,
    token_url: &str,
) -> Result<UsageSnapshot> {
    let slot = refresh_slot(credentials, api_base, token_url).await;
    let (token, renewed) = access_token(client, credentials, token_url, &slot, None).await?;
    let result = fetch_quota(client, credentials, api_base, &token).await;
    if !matches!(result, Err(CautError::AuthExpired { .. })) || credentials.refresh_token.is_none()
    {
        return result;
    }
    if renewed {
        slot.lock().await.reject(&token, credentials);
        return result;
    }
    let (token, _) = access_token(client, credentials, token_url, &slot, Some(&token)).await?;
    let result = fetch_quota(client, credentials, api_base, &token).await;
    if matches!(result, Err(CautError::AuthExpired { .. })) {
        slot.lock().await.reject(&token, credentials);
    }
    result
}

async fn code_assist_json<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T> {
    let response = request
        .send()
        .await
        .map_err(|error| common::map_send_error(Provider::Gemini, &error))?;
    let status = response.status();
    if let Some(error) = common::rate_limit_error(Provider::Gemini, &response) {
        return Err(error);
    }
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(CautError::AuthExpired {
            provider: Provider::Gemini.cli_name().to_owned(),
        });
    }
    if !status.is_success() {
        return Err(common::status_error(
            Provider::Gemini,
            status,
            "Code Assist quota request failed",
        ));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|error| common::map_send_error(Provider::Gemini, &error))?;
    serde_json::from_slice(&bytes).map_err(|_| {
        CautError::ParseResponse("Gemini returned an invalid Code Assist response".to_owned())
    })
}

async fn fetch_quota(
    client: &Client,
    credentials: &Credentials,
    api_base: &str,
    token: &str,
) -> Result<UsageSnapshot> {
    let base = api_base.trim_end_matches('/');
    let requested_project = credentials.project();
    let mut request = json!({
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI"
        }
    });
    if let Some(project) = &requested_project {
        request["cloudaicompanionProject"] = json!(project);
        request["metadata"]["duetProject"] = json!(project);
    }
    let account: CodeAssistResponse = code_assist_json(
        client
            .post(format!("{base}/v1internal:loadCodeAssist"))
            .bearer_auth(token)
            .json(&request),
    )
    .await?;
    // Code Assist may assign a managed project even when the caller supplied one.
    let project = nonempty(account.cloudaicompanion_project)
        .or(requested_project)
        .ok_or_else(|| {
            common::fetch_failed(
                Provider::Gemini,
                "Code Assist returned no project; finish signing in with `gemini` or configure a project (--native-project when linking a home, GOOGLE_CLOUD_PROJECT otherwise)",
            )
        })?;
    let quota: QuotaResponse = code_assist_json(
        client
            .post(format!("{base}/v1internal:retrieveUserQuota"))
            .bearer_auth(token)
            .json(&json!({"project": project})),
    )
    .await?;
    let balance = account
        .paid_tier
        .as_ref()
        .and_then(Tier::google_one_credits);
    let tier = account.paid_tier.or(account.current_tier);
    let plan = tier.and_then(|tier| nonempty(tier.name).or_else(|| nonempty(tier.id)));
    normalize_quota(
        quota,
        ProviderIdentity {
            account_email: credentials.email.clone(),
            account_organization: Some(project),
            login_method: Some(plan.unwrap_or_else(|| "oauth".to_owned())),
        },
        balance,
    )
}

fn normalize_quota(
    quota: QuotaResponse,
    identity: ProviderIdentity,
    balance: Option<CreditBalance>,
) -> Result<UsageSnapshot> {
    let mut snapshot = UsageSnapshot {
        identity: Some(identity),
        balances: balance.into_iter().collect(),
        ..UsageSnapshot::empty()
    };
    for bucket in quota.buckets {
        // An omitted remainingAmount is normal (in particular at 100% full).
        // A missing/invalid fraction is unknown, never an invented 0% usage.
        let Some(remaining) = bucket
            .remaining_fraction
            .filter(|fraction| fraction.is_finite() && (0.0..=1.0).contains(fraction))
        else {
            continue;
        };
        let window = RateWindow {
            used_percent: (1.0 - remaining) * 100.0,
            window_minutes: None,
            resets_at: bucket
                .reset_time
                .as_deref()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|time| time.with_timezone(&Utc)),
            reset_description: None,
        };
        let label = nonempty(bucket.model_id).unwrap_or_else(|| "All models".to_owned());
        let lower = label.to_ascii_lowercase();
        let slot = if lower.contains("flash-lite") {
            Some(&mut snapshot.tertiary)
        } else if lower.contains("flash") {
            Some(&mut snapshot.secondary)
        } else if lower.contains("pro") {
            Some(&mut snapshot.primary)
        } else {
            None
        };
        if let Some(slot) = slot
            && slot
                .as_ref()
                .is_none_or(|previous| window.used_percent > previous.used_percent)
        {
            *slot = Some(window.clone());
        }
        snapshot.scoped.push(ScopedWindow {
            label,
            kind: nonempty(bucket.token_type),
            severity: None,
            is_active: false,
            window,
        });
    }
    snapshot.scoped.sort_by(|left, right| {
        left.label
            .cmp(&right.label)
            .then(left.kind.cmp(&right.kind))
    });
    if snapshot.scoped.is_empty() && snapshot.balances.is_empty() {
        return Err(CautError::ParseResponse(
            "Gemini returned no usable quota buckets (remainingFraction is required)".to_owned(),
        ));
    }
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::SourceMode;
    use wiremock::matchers::{body_json, body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const QUOTA_FIXTURE: &str = include_str!("../../../tests/fixtures/gemini/quota.json");

    fn quota_fixture() -> Value {
        serde_json::from_str(QUOTA_FIXTURE).unwrap()
    }

    fn test_client() -> Client {
        common::http_client().unwrap()
    }

    fn credentials(value: &Value) -> Credentials {
        Credentials::parse(&value.to_string()).unwrap()
    }

    struct EnvGuard {
        name: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvGuard {
        fn set(name: &'static str, value: Option<&str>) -> Self {
            assert!(crate::test_utils::env_lock_held());
            let previous = std::env::var_os(name);
            // SAFETY: credential-discovery tests hold the shared environment
            // lock; this guard restores the original value before unlocking.
            #[allow(unsafe_code)]
            unsafe {
                match value {
                    Some(value) => std::env::set_var(name, value),
                    None => std::env::remove_var(name),
                }
            }
            Self { name, previous }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            #[allow(unsafe_code)]
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var(self.name, value),
                    None => std::env::remove_var(self.name),
                }
            }
        }
    }

    fn isolate_env(home: &std::path::Path) -> Vec<EnvGuard> {
        let mut guards = vec![EnvGuard::set("GEMINI_CLI_HOME", home.to_str())];
        for name in [
            "GEMINI_ACCESS_TOKEN",
            "GOOGLE_CLOUD_ACCESS_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
            "GOOGLE_CLOUD_PROJECT_ID",
            "GEMINI_OAUTH_CLIENT_ID",
            "GEMINI_OAUTH_CLIENT_SECRET",
        ] {
            guards.push(EnvGuard::set(name, None));
        }
        guards
    }

    async fn mount_quota(server: &MockServer, token: &str) {
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .and(header("authorization", format!("Bearer {token}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "cloudaicompanionProject": "quota-project",
                "currentTier": {"id": "free-tier", "name": "Free"},
                "paidTier": {"id": "premium-tier", "name": "Google AI Pro"}
            })))
            .expect(1)
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1internal:retrieveUserQuota"))
            .and(header("authorization", format!("Bearer {token}")))
            .and(body_json(json!({"project": "quota-project"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(quota_fixture()))
            .expect(1)
            .mount(server)
            .await;
    }

    #[test]
    fn parses_cli_credentials_and_id_token_identity() {
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"email":"person@example.com"}"#);
        let creds = credentials(&json!({
            "access_token": " access ",
            "refresh_token": " refresh ",
            "expiry_date": 1_900_000_000_000_i64,
            "id_token": format!("header.{claims}.signature")
        }));
        assert_eq!(creds.access_token.as_deref(), Some("access"));
        assert_eq!(creds.refresh_token.as_deref(), Some("refresh"));
        assert_eq!(creds.email.as_deref(), Some("person@example.com"));
        assert!(creds.has_fresh_access_token(1_800_000_000_000));
    }

    #[test]
    fn parses_refresh_only_authorized_user_adc() {
        let creds = credentials(&json!({
            "type": "authorized_user",
            "client_id": "user-client",
            "client_secret": "public-client-secret",
            "refresh_token": "adc-refresh",
            "quota_project_id": "billing-project",
            "client_email": "person@example.com"
        }));
        assert!(creds.access_token.is_none());
        assert!(!creds.has_fresh_access_token(0));
        assert_eq!(creds.project().as_deref(), Some("billing-project"));
        assert_eq!(creds.email.as_deref(), Some("person@example.com"));
    }

    #[test]
    fn rejects_invalid_credentials_without_echoing_secret_values() {
        for raw in [
            "null",
            "[]",
            "{}",
            r#"{"access_token":"  "}"#,
            r#"{"access_token":42,"private_key":"sensitive-marker"}"#,
            r#"{"type":"service_account","access_token":"sensitive-marker"}"#,
            r#"{"access_token":"sensitive-marker","expiry_date":"wrong"}"#,
        ] {
            let error = Credentials::parse(raw).err().expect("invalid credentials");
            assert!(matches!(error, CautError::AuthInvalid { .. }));
            assert!(!error.to_string().contains("sensitive-marker"));
        }
        assert!(Credentials::from_token("AIza-api-key").is_err());
        assert!(Credentials::from_token("Bearer ").is_err());
    }

    #[test]
    fn honors_expiry_and_refresh_margin() {
        let mut creds = credentials(&json!({"access_token": "access"}));
        assert!(creds.has_fresh_access_token(100_000));
        for expiry in [-1, 0, 99_999, 100_000, 160_000] {
            creds.expiry_date = Some(expiry);
            assert!(!creds.has_fresh_access_token(100_000));
        }
        creds.expiry_date = Some(160_001);
        assert!(creds.has_fresh_access_token(100_000));
    }

    #[test]
    fn selected_account_does_not_borrow_local_credentials_or_identity() {
        let ctx = FetchContext::with_account("selected", " Bearer selected-token ");
        let creds = load_credentials(&ctx).unwrap();
        assert_eq!(creds.access_token.as_deref(), Some("selected-token"));
        assert!(creds.refresh_token.is_none());
        assert!(creds.email.is_none());
        assert!(creds.project().is_none());
        let ctx = FetchContext::with_account("broken", "{malformed-json");
        assert!(matches!(
            load_credentials(&ctx),
            Err(CautError::AuthInvalid { .. })
        ));
    }

    #[test]
    fn selected_account_project_wins_over_process_default() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _env = isolate_env(dir.path());
        let _project = EnvGuard::set("GOOGLE_CLOUD_PROJECT", Some("process-default"));
        for (raw, expected) in [
            (
                r#"{"access_token":"token","project_id":"named","quota_project_id":"billing"}"#,
                "named",
            ),
            (
                r#"{"access_token":"token","quota_project_id":"billing"}"#,
                "billing",
            ),
            ("token", "process-default"),
        ] {
            let ctx = FetchContext::with_account("selected", raw);
            assert_eq!(
                credentials_for(&ctx).unwrap().project().as_deref(),
                Some(expected)
            );
            let first = credential_fingerprint(&ctx).unwrap();
            let _other = EnvGuard::set("GOOGLE_CLOUD_PROJECT", Some("other-project"));
            assert_eq!(
                first == credential_fingerprint(&ctx).unwrap(),
                expected != "process-default"
            );
        }
        fs::create_dir_all(dir.path().join(".gemini")).unwrap();
        fs::write(
            credential_path().unwrap(),
            r#"{"access_token":"local","quota_project_id":"billing"}"#,
        )
        .unwrap();
        assert_eq!(
            credentials_for(&FetchContext::default())
                .unwrap()
                .project()
                .as_deref(),
            Some("process-default")
        );
    }

    #[test]
    fn cached_identity_uses_only_the_active_google_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oauth_creds.json");
        fs::write(
            dir.path().join("google_accounts.json"),
            r#"{"active":"active@example.com","old":["other@example.com"]}"#,
        )
        .unwrap();
        assert_eq!(
            read_cached_email(&path).as_deref(),
            Some("active@example.com")
        );
        fs::write(
            dir.path().join("google_accounts.json"),
            r#"{"active":null}"#,
        )
        .unwrap();
        assert!(read_cached_email(&path).is_none());
    }

    #[test]
    fn refresh_client_metadata_comes_from_credentials_or_explicit_environment() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _env = isolate_env(dir.path());
        let _id = EnvGuard::set("GEMINI_OAUTH_CLIENT_ID", Some("configured-client"));
        let _secret = EnvGuard::set("GEMINI_OAUTH_CLIENT_SECRET", Some("configured-secret"));
        let mut configured = credentials(&json!({"refresh_token": "refresh"}));
        resolve_client_metadata(&mut configured);
        assert_eq!(configured.client_id.as_deref(), Some("configured-client"));
        assert_eq!(
            configured.client_secret.as_deref(),
            Some("configured-secret")
        );

        let mut stored = credentials(&json!({
            "refresh_token": "refresh", "client_id": "stored-client", "client_secret": "stored-secret"
        }));
        resolve_client_metadata(&mut stored);
        assert_eq!(stored.client_id.as_deref(), Some("stored-client"));
        assert_eq!(stored.client_secret.as_deref(), Some("stored-secret"));
        stored.client_secret = None;
        resolve_client_metadata(&mut stored);
        assert!(
            stored.client_secret.is_none(),
            "must not mix different clients' metadata"
        );
    }

    #[test]
    fn reads_literal_metadata_from_verified_installed_bundle() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bundle")).unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"@google/gemini-cli","bin":{"gemini":"bundle/gemini.js"}}"#,
        )
        .unwrap();
        let executable = dir.path().join("bundle/gemini.js");
        fs::write(
            &executable,
            "const OAUTH_CLIENT_ID = 'fixture-client';\nconst OAUTH_CLIENT_SECRET = 'fixture-secret';\n",
        ).unwrap();
        let client = installed_client_from_executable(&executable).unwrap();
        assert_eq!(client.id, "fixture-client");
        assert_eq!(client.secret, "fixture-secret");
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"unrelated-package"}"#,
        )
        .unwrap();
        assert!(installed_client_from_executable(&executable).is_none());
    }

    #[test]
    fn reads_metadata_from_installed_core_package_layout() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("dist")).unwrap();
        fs::write(
            dir.path().join("package.json"),
            r#"{"name":"@google/gemini-cli","bin":{"gemini":"dist/index.js"}}"#,
        )
        .unwrap();
        let executable = dir.path().join("dist/index.js");
        fs::write(&executable, "// module-based CLI entry point\n").unwrap();
        let core = dir
            .path()
            .join("node_modules/@google/gemini-cli-core/dist/src/code_assist");
        fs::create_dir_all(&core).unwrap();
        fs::write(
            core.join("oauth2.js"),
            "const OAUTH_CLIENT_ID =\n  \"fixture-module-client\";\nconst OAUTH_CLIENT_SECRET = \"fixture-module-secret\";\n",
        ).unwrap();
        let client = installed_client_from_executable(&executable).unwrap();
        assert_eq!(client.id, "fixture-module-client");
        assert_eq!(client.secret, "fixture-module-secret");
    }

    fn write_npm_cli_package(prefix: &Path) -> PathBuf {
        let package = prefix.join("node_modules/@google/gemini-cli");
        fs::create_dir_all(package.join("bundle")).unwrap();
        fs::write(
            package.join("package.json"),
            r#"{"name":"@google/gemini-cli","bin":{"gemini":"bundle/gemini.js"}}"#,
        )
        .unwrap();
        fs::write(
            package.join("bundle/gemini.js"),
            "const OAUTH_CLIENT_ID = 'fixture-npm-client';\nconst OAUTH_CLIENT_SECRET = 'fixture-npm-secret';\n",
        )
        .unwrap();
        package
    }

    #[test]
    fn reads_declared_package_entry_for_global_and_local_npm_launchers() {
        for relative in [
            "gemini",
            "gemini.cmd",
            "gemini.ps1",
            "node_modules/.bin/gemini",
            "node_modules/.bin/gemini.cmd",
            "node_modules/.bin/gemini.ps1",
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_npm_cli_package(dir.path());
            let launcher = dir.path().join(relative);
            fs::create_dir_all(launcher.parent().unwrap()).unwrap();
            // Launcher text must never supply the client metadata.
            fs::write(
                &launcher,
                "const OAUTH_CLIENT_ID = 'wrong-shim-client';\nconst OAUTH_CLIENT_SECRET = 'wrong-shim-secret';\n",
            )
            .unwrap();
            let client = installed_client_from_executable(&launcher)
                .unwrap_or_else(|| panic!("no client discovered for {relative}"));
            assert_eq!(client.id, "fixture-npm-client", "{relative}");
            assert_eq!(client.secret, "fixture-npm-secret", "{relative}");
        }
    }

    #[test]
    fn npm_launcher_supports_shorthand_bin_and_hoisted_core_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let package = write_npm_cli_package(dir.path());
        let launcher = dir.path().join("gemini.cmd");
        fs::write(&launcher, "not an executable script").unwrap();
        fs::write(
            package.join("package.json"),
            r#"{"name":"@google/gemini-cli","bin":"bundle/gemini.js"}"#,
        )
        .unwrap();
        fs::write(
            package.join("bundle/gemini.js"),
            "// module-based CLI entry point\n",
        )
        .unwrap();
        let core = dir
            .path()
            .join("node_modules/@google/gemini-cli-core/dist/src/code_assist");
        fs::create_dir_all(&core).unwrap();
        fs::write(
            core.join("oauth2.js"),
            "const OAUTH_CLIENT_ID = 'hoisted-client';\nconst OAUTH_CLIENT_SECRET = 'hoisted-secret';\n",
        )
        .unwrap();
        let client = installed_client_from_executable(&launcher).unwrap();
        assert_eq!(client.id, "hoisted-client");
        assert_eq!(client.secret, "hoisted-secret");
    }

    #[test]
    fn npm_discovery_rejects_unverified_manifests_and_escaping_or_missing_bins() {
        let dir = tempfile::tempdir().unwrap();
        let package = write_npm_cli_package(dir.path());
        let launcher = dir.path().join("gemini.cmd");
        fs::write(&launcher, "not an executable script").unwrap();
        let manifest = package.join("package.json");
        for bin in [
            json!(null),
            json!({}),
            json!({"other": "bundle/gemini.js"}),
            json!({"gemini": 42}),
            json!({"gemini": ""}),
            json!({"gemini": "."}),
            json!({"gemini": "missing.js"}),
            json!({"gemini": "../outside.js"}),
            json!({"gemini": "bundle/../bundle/gemini.js"}),
            json!({"gemini": "/outside.js"}),
            json!({"gemini": "C:/outside.js"}),
            json!({"gemini": r"..\outside.js"}),
            json!({"gemini": r"\\server\share\outside.js"}),
        ] {
            fs::write(
                &manifest,
                json!({"name": "@google/gemini-cli", "bin": bin}).to_string(),
            )
            .unwrap();
            assert!(
                installed_client_from_executable(&launcher).is_none(),
                "accepted invalid bin: {bin}"
            );
        }
        for invalid in [
            r#"{"name":"unrelated-package","bin":{"gemini":"bundle/gemini.js"}}"#,
            r#"{"name":"@google/gemini-cli"}"#,
            "{invalid JSON",
        ] {
            fs::write(&manifest, invalid).unwrap();
            assert!(installed_client_from_executable(&launcher).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn executable_symlinks_work_but_declared_bins_cannot_escape_the_package() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let package = write_npm_cli_package(dir.path());
        let executable = dir.path().join("gemini");
        symlink(package.join("bundle/gemini.js"), &executable).unwrap();
        assert_eq!(
            installed_client_from_executable(&executable).unwrap().id,
            "fixture-npm-client"
        );
        let outside = dir.path().join("outside.js");
        fs::write(
            &outside,
            "const OAUTH_CLIENT_ID = 'outside-client';\nconst OAUTH_CLIENT_SECRET = 'outside-secret';\n",
        )
        .unwrap();
        symlink(&outside, package.join("linked.js")).unwrap();
        fs::write(
            package.join("package.json"),
            r#"{"name":"@google/gemini-cli","bin":{"gemini":"linked.js"}}"#,
        )
        .unwrap();
        let launcher = dir.path().join("gemini.cmd");
        fs::write(&launcher, "not an executable script").unwrap();
        assert!(installed_client_from_executable(&launcher).is_none());
        assert!(installed_client_from_executable(&executable).is_none());
    }

    #[test]
    fn refuses_computed_or_conflicting_installed_client_metadata() {
        for source in [
            "const OAUTH_CLIENT_ID = process.env.CLIENT;\nconst OAUTH_CLIENT_SECRET = 'fixture';",
            "const OAUTH_CLIENT_ID = 'fixture';\nconst OAUTH_CLIENT_SECRET = getSecret();",
            "const OAUTH_CLIENT_ID = 'one';\nconst OAUTH_CLIENT_ID = 'two';\nconst OAUTH_CLIENT_SECRET = 'fixture';",
            "// const OAUTH_CLIENT_ID = 'fixture';\n// const OAUTH_CLIENT_SECRET = 'fixture';",
        ] {
            assert!(client_metadata_from_js(source).is_none());
        }
    }

    #[test]
    fn fingerprint_tracks_environment_account_even_when_local_file_is_unchanged() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _env = isolate_env(dir.path());
        fs::create_dir_all(dir.path().join(".gemini")).unwrap();
        fs::write(
            credential_path().unwrap(),
            r#"{"access_token":"local-token"}"#,
        )
        .unwrap();
        let ctx = FetchContext::default();
        let local = credential_fingerprint(&ctx).unwrap();
        let _first = EnvGuard::set("GEMINI_ACCESS_TOKEN", Some("first-env-token"));
        let first = credential_fingerprint(&ctx).unwrap();
        assert_ne!(first, local);
        assert_eq!(first.len(), 64);
        assert!(!first.contains("first-env-token"));
        let _second = EnvGuard::set("GEMINI_ACCESS_TOKEN", Some("second-env-token"));
        assert_ne!(credential_fingerprint(&ctx).unwrap(), first);

        let selected = FetchContext::with_account("chosen", "chosen-token");
        let selected_scope = credential_fingerprint(&selected).unwrap();
        let _third = EnvGuard::set("GEMINI_ACCESS_TOKEN", Some("third-env-token"));
        assert_eq!(credential_fingerprint(&selected).unwrap(), selected_scope);
        let _clear = EnvGuard::set("GEMINI_ACCESS_TOKEN", None);
        let _cloud = EnvGuard::set("GOOGLE_CLOUD_ACCESS_TOKEN", Some("cloud-env-token"));
        assert_ne!(credential_fingerprint(&ctx).unwrap(), local);
    }

    #[test]
    fn fingerprint_tracks_adc_fallback_and_prefers_existing_cli_credentials() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _env = isolate_env(dir.path());
        let adc = dir.path().join("adc.json");
        fs::write(
            &adc,
            r#"{"type":"authorized_user","refresh_token":"first"}"#,
        )
        .unwrap();
        let _adc = EnvGuard::set("GOOGLE_APPLICATION_CREDENTIALS", adc.to_str());
        let ctx = FetchContext::default();
        let first = credential_fingerprint(&ctx).unwrap();
        fs::write(
            &adc,
            r#"{"type":"authorized_user","refresh_token":"second"}"#,
        )
        .unwrap();
        assert_ne!(credential_fingerprint(&ctx).unwrap(), first);
        fs::create_dir_all(dir.path().join(".gemini")).unwrap();
        fs::write(credential_path().unwrap(), r#"{"access_token":"local"}"#).unwrap();
        let local = credential_fingerprint(&ctx).unwrap();
        fs::write(
            &adc,
            "invalid ADC is irrelevant when local credentials exist",
        )
        .unwrap();
        assert_eq!(credential_fingerprint(&ctx).unwrap(), local);
    }

    #[test]
    fn fingerprint_tracks_cached_identity_and_effective_project() {
        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _env = isolate_env(dir.path());
        fs::create_dir_all(dir.path().join(".gemini")).unwrap();
        fs::write(credential_path().unwrap(), r#"{"access_token":"local"}"#).unwrap();
        let accounts = dir.path().join(".gemini/google_accounts.json");
        fs::write(&accounts, r#"{"active":"first@example.com"}"#).unwrap();
        let ctx = FetchContext::default();
        let first = credential_fingerprint(&ctx).unwrap();
        fs::write(&accounts, r#"{"active":"second@example.com"}"#).unwrap();
        let second = credential_fingerprint(&ctx).unwrap();
        assert_ne!(first, second);
        let _project = EnvGuard::set("GOOGLE_CLOUD_PROJECT", Some("different-project"));
        assert_ne!(credential_fingerprint(&ctx).unwrap(), second);
    }

    #[test]
    fn auth_health_and_summary_use_the_effective_credential_and_known_expiry() {
        use crate::core::credential_health::{CredentialHealth, JwtHealth};

        let _lock = crate::test_utils::lock_env();
        let dir = tempfile::tempdir().unwrap();
        let _env = isolate_env(dir.path());
        fs::create_dir_all(dir.path().join(".gemini")).unwrap();
        let path = credential_path().unwrap();
        let _client_id = EnvGuard::set("GEMINI_OAUTH_CLIENT_ID", Some("fixture-client"));
        let _client_secret = EnvGuard::set("GEMINI_OAUTH_CLIENT_SECRET", Some("fixture-secret"));
        fs::write(
            &path,
            r#"{"access_token":"ya29.expired","refresh_token":"1//refresh","expiry_date":1}"#,
        )
        .unwrap();
        let CredentialHealth::OAuth(local) = credential_health() else {
            panic!("expected local OAuth health");
        };
        assert!(matches!(local.access, JwtHealth::Expired { .. }));
        assert!(local.can_refresh);
        assert!(auth_summary().unwrap().contains("refresh available"));
        {
            let _token = EnvGuard::set("GEMINI_ACCESS_TOKEN", Some("ya29.override"));
            let CredentialHealth::OAuth(overridden) = credential_health() else {
                panic!("expected environment OAuth health");
            };
            assert_eq!(overridden.access, JwtHealth::NoExpiration);
            assert!(!overridden.can_refresh);
            assert!(auth_summary().unwrap().contains("expiry not recorded"));
        }
        fs::write(&path, r#"{"access_token":"ya29.expired","expiry_date":1}"#).unwrap();
        assert!(matches!(auth_summary(), Err(CautError::AuthExpired { .. })));
    }

    #[test]
    fn selected_token_enables_oauth_strategy_only() {
        let plan = fetch_plan();
        let ctx = FetchContext::with_account("selected", "selected-token");
        assert_eq!(plan.for_mode(SourceMode::Auto).len(), 1);
        assert_eq!(plan.for_mode(SourceMode::OAuth).len(), 1);
        assert!((plan.strategies[0].is_available)(&ctx));
        assert!(plan.for_mode(SourceMode::Api).is_empty());
        assert!(plan.for_mode(SourceMode::Cli).is_empty());
    }

    #[test]
    fn quota_fixture_preserves_scopes_and_the_strictest_model_family_limit() {
        let quota = serde_json::from_str(QUOTA_FIXTURE).unwrap();
        let snapshot = normalize_quota(quota, ProviderIdentity::default(), None).unwrap();
        assert_eq!(snapshot.scoped.len(), 5);
        assert!((snapshot.primary.as_ref().unwrap().used_percent - 75.0).abs() < f64::EPSILON);
        assert!(snapshot.secondary.as_ref().unwrap().used_percent.abs() < f64::EPSILON);
        assert!((snapshot.tertiary.as_ref().unwrap().used_percent - 100.0).abs() < f64::EPSILON);
        assert_eq!(snapshot.exhausted_scoped().len(), 1);
        assert_eq!(
            snapshot.exhausted_scoped()[0].label,
            "gemini-2.5-flash-lite"
        );
        assert_eq!(
            snapshot.primary.unwrap().resets_at.unwrap().to_rfc3339(),
            "2030-01-02T04:04:05+00:00"
        );
        assert!(
            snapshot
                .scoped
                .iter()
                .all(|scope| scope.window.window_minutes.is_none())
        );
    }

    #[test]
    fn unknown_models_remain_visible_without_becoming_pro_or_flash() {
        let quota = serde_json::from_value(json!({"buckets": [{
            "modelId": "gemini-new-family",
            "tokenType": "INPUT_TOKENS",
            "remainingFraction": 0.0,
            "resetTime": "invalid-timestamp"
        }]}))
        .unwrap();
        let snapshot = normalize_quota(quota, ProviderIdentity::default(), None).unwrap();
        assert!(snapshot.has_quota());
        assert!(snapshot.primary.is_none());
        assert!(snapshot.secondary.is_none());
        assert!(snapshot.tertiary.is_none());
        assert_eq!(snapshot.exhausted_scoped().len(), 1);
        assert!(snapshot.scoped[0].window.resets_at.is_none());
    }

    #[test]
    fn missing_or_invalid_fractions_are_unknown_instead_of_unused_quota() {
        for value in [
            json!({}),
            json!({"buckets": []}),
            json!({"buckets": [{"modelId": "gemini-2.5-pro", "remainingAmount": "100"}]}),
            json!({"buckets": [{"remainingFraction": -0.1}, {"remainingFraction": 1.1}]}),
        ] {
            let quota = serde_json::from_value(value).unwrap();
            assert!(matches!(
                normalize_quota(quota, ProviderIdentity::default(), None),
                Err(CautError::ParseResponse(_))
            ));
        }
    }

    #[tokio::test]
    async fn fetch_pipeline_uses_selected_account_and_configured_api_base() {
        let server = MockServer::start().await;
        mount_quota(&server, "selected-token").await;
        let ctx = FetchContext {
            api_base: Some(server.uri()),
            ..FetchContext::with_account("selected", "selected-token")
        };
        let outcome = crate::core::pipeline::fetch_provider_with_context(
            Provider::Gemini,
            SourceMode::Auto,
            &ctx,
        )
        .await;
        assert_eq!(outcome.source_label, "oauth");
        assert_eq!(outcome.attempts.len(), 1);
        let snapshot = outcome.result.unwrap();
        assert_eq!(snapshot.scoped.len(), 5);
        let identity = snapshot.identity.unwrap();
        assert!(identity.account_email.is_none());
        assert_eq!(
            identity.account_organization.as_deref(),
            Some("quota-project")
        );
        assert_eq!(identity.plan(), Some("Google AI Pro"));
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|request| {
            request
                .headers
                .get("user-agent")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("caut/")
        }));
    }

    #[tokio::test]
    async fn managed_project_routing_keeps_paid_credits_without_quota_buckets() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .and(body_json(json!({
                "cloudaicompanionProject": "requested",
                "metadata": {
                    "duetProject": "requested",
                    "ideType": "IDE_UNSPECIFIED",
                    "platform": "PLATFORM_UNSPECIFIED",
                    "pluginType": "GEMINI"
                }
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "cloudaicompanionProject": "managed",
                "paidTier": {"name": "Pro", "availableCredits": [
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "100"},
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "25"},
                    {"creditType": "CREDIT_TYPE_UNSPECIFIED", "creditAmount": "300"}
                ]}
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1internal:retrieveUserQuota"))
            .and(body_json(json!({"project": "managed"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"buckets": []})))
            .expect(1)
            .mount(&server)
            .await;
        let credentials = credentials(&json!({"access_token": "token", "project_id": "requested"}));
        let snapshot = fetch_quota(&test_client(), &credentials, &server.uri(), "token")
            .await
            .unwrap();
        assert_eq!(
            snapshot
                .identity
                .as_ref()
                .unwrap()
                .account_organization
                .as_deref(),
            Some("managed")
        );
        assert_eq!(
            snapshot.balances,
            [CreditBalance {
                scope: "Google One AI".to_owned(),
                remaining: 125.0,
                currency_code: "credits".to_owned(),
            }]
        );
        assert!(snapshot.worst_used_percent().is_none());
    }

    #[test]
    fn invalid_or_missing_credit_amount_is_distinct_from_an_empty_wallet() {
        for (entries, expected) in [
            (json!(null), None),
            (json!([]), None),
            (
                json!([{"creditType": "GOOGLE_ONE_AI", "creditAmount": "0"}]),
                Some(0.0),
            ),
            (
                json!([
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "10"},
                    {"creditType": "GOOGLE_ONE_AI", "creditAmount": "unknown"}
                ]),
                None,
            ),
        ] {
            let tier: Tier = serde_json::from_value(json!({"availableCredits": entries})).unwrap();
            assert_eq!(
                tier.google_one_credits().map(|balance| balance.remaining),
                expected
            );
        }
    }

    #[tokio::test]
    async fn expired_credentials_refresh_before_fetching_quota() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=refresh%2B%26token"))
            .and(body_string_contains("client_id=custom-client"))
            .and(body_string_contains("client_secret=custom-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-token", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        mount_quota(&server, "fresh-token").await;
        let creds = credentials(&json!({
            "access_token": "expired-token",
            "refresh_token": "refresh+&token",
            "client_id": "custom-client",
            "client_secret": "custom-secret",
            "expiry_date": 1,
            "email": "person@example.com"
        }));
        let snapshot = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap();
        assert!(snapshot.has_quota());
        assert_eq!(
            snapshot.identity.unwrap().account_email.as_deref(),
            Some("person@example.com")
        );
    }

    #[tokio::test]
    async fn expired_native_credentials_refresh_using_npm_launcher_metadata() {
        let dir = tempfile::tempdir().unwrap();
        write_npm_cli_package(dir.path());
        let launcher = dir.path().join(if cfg!(windows) {
            "gemini.cmd"
        } else {
            "gemini"
        });
        fs::write(&launcher, "this launcher must never be executed").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let original =
            r#"{"access_token":"expired-token","refresh_token":"npm-refresh","expiry_date":1}"#;
        let credential_file = dir.path().join(".gemini/oauth_creds.json");
        fs::create_dir_all(credential_file.parent().unwrap()).unwrap();
        fs::write(&credential_file, original).unwrap();
        let creds = {
            let _lock = crate::test_utils::lock_env();
            let _env = isolate_env(dir.path());
            let _path = EnvGuard::set("PATH", dir.path().to_str());
            #[cfg(windows)]
            let _extensions = EnvGuard::set("PATHEXT", Some(".COM;.EXE;.BAT;.CMD"));
            assert!(auth_summary().unwrap().contains("refresh available"));
            credentials_for(&FetchContext::default()).unwrap()
        };
        assert_eq!(creds.client_id.as_deref(), Some("fixture-npm-client"));
        assert_eq!(creds.client_secret.as_deref(), Some("fixture-npm-secret"));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(header("content-type", "application/x-www-form-urlencoded"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=npm-refresh"))
            .and(body_string_contains("client_id=fixture-npm-client"))
            .and(body_string_contains("client_secret=fixture-npm-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "fresh-npm-token", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        mount_quota(&server, "fresh-npm-token").await;
        let snapshot = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap();
        assert!(snapshot.has_quota());
        assert_eq!(fs::read_to_string(credential_file).unwrap(), original);
    }

    #[tokio::test]
    async fn concurrent_refreshes_share_a_token_only_for_the_same_account() {
        let server = MockServer::start().await;
        for (refresh, access) in [
            ("first-refresh", "first-access"),
            ("second-refresh", "second-access"),
        ] {
            Mock::given(method("POST"))
                .and(path("/token"))
                .and(body_string_contains(format!("refresh_token={refresh}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": access, "expires_in": 3600
                })))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = test_client();
        let first =
            credentials(&json!({"refresh_token": "first-refresh", "client_id": "fixture-client"}));
        let second =
            credentials(&json!({"refresh_token": "second-refresh", "client_id": "fixture-client"}));
        let url = format!("{}/token", server.uri());
        let first_slot = refresh_slot(&first, &server.uri(), &url).await;
        let also_first = refresh_slot(&first, &server.uri(), &url).await;
        let second_slot = refresh_slot(&second, &server.uri(), &url).await;
        let (a, b, c) = tokio::join!(
            access_token(&client, &first, &url, &first_slot, None),
            access_token(&client, &first, &url, &also_first, None),
            access_token(&client, &second, &url, &second_slot, None),
        );
        assert_eq!(a.unwrap().0, "first-access");
        assert_eq!(b.unwrap().0, "first-access");
        assert_eq!(c.unwrap().0, "second-access");
    }

    #[tokio::test]
    async fn revoked_refresh_token_is_reported_without_credential_leaks() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant", "error_description": "sensitive-refresh-marker"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let creds = credentials(
            &json!({"refresh_token": "sensitive-refresh-marker", "client_id": "fixture-client"}),
        );
        let error = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(!error.to_string().contains("sensitive-refresh-marker"));
    }

    #[tokio::test]
    async fn expired_access_token_without_refresh_never_calls_usage_api() {
        let server = MockServer::start().await;
        let creds = credentials(&json!({"access_token": "expired", "expiry_date": 1}));
        let error = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CautError::AuthExpired { .. }));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn missing_refresh_client_preserves_valid_tokens_and_fails_actionably_after_expiry() {
        let server = MockServer::start().await;
        let mut creds = credentials(&json!({
            "access_token": "valid-token", "refresh_token": "refresh",
            "expiry_date": Utc::now().timestamp_millis() + 30_000
        }));
        let url = format!("{}/token", server.uri());
        let slot = refresh_slot(&creds, &server.uri(), &url).await;
        assert_eq!(
            access_token(&test_client(), &creds, &url, &slot, None)
                .await
                .unwrap()
                .0,
            "valid-token"
        );
        creds.expiry_date = Some(1);
        let error = access_token(&test_client(), &creds, &url, &slot, None)
            .await
            .unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(error.to_string().contains("GEMINI_OAUTH_CLIENT_ID"));
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn rejected_unexpired_token_refreshes_and_retries_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .and(header("authorization", "Bearer old-token"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "new-token", "expires_in": 3600
            })))
            .expect(1)
            .mount(&server)
            .await;
        mount_quota(&server, "new-token").await;
        let creds = credentials(
            &json!({"access_token": "old-token", "refresh_token": "refresh", "client_id": "fixture-client"}),
        );
        assert!(
            fetch_with_credentials(
                &test_client(),
                &creds,
                &server.uri(),
                &format!("{}/token", server.uri()),
            )
            .await
            .unwrap()
            .has_quota()
        );
        server.verify().await;
        server.reset().await;
        mount_quota(&server, "new-token").await;
        // The watch loop reads the same credentials file on its next pass.
        // Only the renewed token works; replaying the original gets a 404.
        assert!(
            fetch_with_credentials(
                &test_client(),
                &creds,
                &server.uri(),
                &format!("{}/token", server.uri()),
            )
            .await
            .unwrap()
            .has_quota()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn permission_denial_at_quota_does_not_refresh_or_echo_the_response() {
        let server = MockServer::start().await;
        Mock::given(path("/v1internal:loadCodeAssist"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"cloudaicompanionProject": "assigned"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1internal:retrieveUserQuota"))
            .respond_with(ResponseTemplate::new(403).set_body_string("echoed-credential"))
            .expect(1)
            .mount(&server)
            .await;
        let creds = credentials(
            &json!({"access_token": "active", "refresh_token": "refresh", "client_id": "client"}),
        );
        let error = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(error.to_string().contains("403"));
        assert!(!error.to_string().contains("echoed-credential"));
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn freshly_renewed_token_rejected_once_is_evicted_for_next_poll() {
        let server = MockServer::start().await;
        Mock::given(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "rejected", "expires_in": 3600})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(path("/v1internal:loadCodeAssist"))
            .and(header("authorization", "Bearer rejected"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        let creds = credentials(&json!({"refresh_token": "refresh-only", "client_id": "client"}));
        let url = format!("{}/token", server.uri());
        let client = test_client();
        let error = fetch_with_credentials(&client, &creds, &server.uri(), &url)
            .await
            .unwrap_err();
        assert!(matches!(error, CautError::AuthExpired { .. }));
        server.verify().await;
        server.reset().await;
        Mock::given(path("/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": "replacement", "expires_in": 3600})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_quota(&server, "replacement").await;
        assert!(
            fetch_with_credentials(&client, &creds, &server.uri(), &url)
                .await
                .unwrap()
                .has_quota()
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn rate_limits_do_not_trigger_token_refresh() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .respond_with(ResponseTemplate::new(429))
            .expect(1)
            .mount(&server)
            .await;
        let creds = credentials(&json!({"access_token": "access", "refresh_token": "refresh"}));
        let error = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CautError::RateLimited { .. }));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn token_refresh_preserves_the_providers_cooldown() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1800"))
            .expect(1)
            .mount(&server)
            .await;
        let result = refresh_access_token(
            &common::http_client().unwrap(),
            &server.uri(),
            "refresh-token",
            "client-id",
            None,
        )
        .await;
        let Err(error) = result else {
            panic!("OAuth refresh must retain throttling");
        };
        assert_eq!(
            error.retry_after(),
            Some(std::time::Duration::from_secs(1800))
        );
        assert!(matches!(error, CautError::RateLimited { .. }));
    }

    #[tokio::test]
    async fn missing_project_does_not_onboard_or_request_unscoped_quota() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1internal:loadCodeAssist"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"allowedTiers": []})))
            .expect(1)
            .mount(&server)
            .await;
        let creds = credentials(&json!({"access_token": "access"}));
        let error = fetch_with_credentials(
            &test_client(),
            &creds,
            &server.uri(),
            &format!("{}/token", server.uri()),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, CautError::FetchFailed { .. }));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}
