//! References to Gemini CLI's file-backed OAuth profiles.
//!
//! The native home is the value of `GEMINI_CLI_HOME`, with `.gemini` appended
//! by Gemini CLI. Only paths and one-way identity digests enter caut's registry;
//! native token rotation and persistence remain owned by Gemini CLI.
//!
//! Contract: google-gemini/gemini-cli at
//! `2ecf9dce45c43d3277b417a482ec70965cc66203`, `utils/paths.ts`,
//! `config/storage.ts`, and `code_assist/oauth2.ts`.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Credentials;
use crate::error::{CautError, Result};

const MAX_CREDENTIAL_BYTES: u64 = 1_048_576;

/// A named Gemini CLI file login, bound to its enrolled home and identity.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeminiProfile {
    home: PathBuf,
    credentials_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    principal: Option<String>,
    refresh_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
}

struct NativeCredential {
    credentials: Credentials,
    path: PathBuf,
    principal: Option<String>,
    refresh_identity: String,
}

impl GeminiProfile {
    pub(crate) fn link(home: &Path, project: Option<&str>) -> Result<Self> {
        let home = home.canonicalize().map_err(|_| {
            CautError::Config(
                "--native-home must name an existing Gemini CLI home containing .gemini/oauth_creds.json"
                    .into(),
            )
        })?;
        let native = read_native(&home).ok_or_else(|| {
            CautError::Config(
                "The selected Gemini home needs .gemini/oauth_creds.json with user OAuth credentials and a refresh token; encrypted credential stores are not linked"
                    .into(),
            )
        })?;
        let project = match project {
            Some(value) => Some(validate_project(value)?),
            None => native
                .credentials
                .project()
                .map(|value| validate_project(&value))
                .transpose()?,
        };
        Ok(Self {
            home,
            credentials_path: native.path,
            principal: native.principal,
            refresh_identity: native.refresh_identity,
            project,
        })
    }

    /// Read exactly the enrolled file. A new native access token is accepted,
    /// but a replaced login or a retargeted home/file cannot inherit history.
    pub(crate) fn credential(&self) -> Option<String> {
        let native = self.verified_login()?;
        let credentials = native.credentials;
        Some(
            json!({
                "access_token": credentials.access_token,
                "refresh_token": credentials.refresh_token,
                "expiry_date": credentials.expiry_date,
                "client_id": credentials.client_id,
                "client_secret": credentials.client_secret,
                "type": credentials.credential_type,
                "email": credentials.email,
                "id_token": credentials.id_token,
                // The linked project is explicit or captured at enrollment.
                // Ambient process projects and another profile's account cache
                // cannot change this account's identity or quota selection.
                "project_id": self.project,
            })
            .to_string(),
        )
    }

    fn verified_login(&self) -> Option<NativeCredential> {
        let native = read_native(&self.home)?;
        if native.path != self.credentials_path {
            return None;
        }
        let identity_matches = match (&self.principal, &native.principal) {
            (Some(enrolled), Some(current)) => enrolled == current,
            // Native refresh responses may omit the ID token. In that case
            // the same refresh credential still establishes the enrolled login.
            _ => self.refresh_identity == native.refresh_identity,
        };
        identity_matches.then_some(native)
    }

    /// Resolve the enrolled native home and project without exposing tokens.
    /// Gemini CLI remains responsible for refreshing and persisting its login.
    pub(crate) fn verified_launch_home(&self) -> Result<(PathBuf, Option<String>)> {
        self.verified_login().ok_or_else(|| CautError::AuthInvalid {
            provider: "gemini".into(),
            reason: "the linked Gemini home is unavailable or its login identity changed; check .gemini/oauth_creds.json or link the new account".into(),
        })?;
        Ok((self.home.clone(), self.project.clone()))
    }

    pub(crate) fn already_links(&self, candidate: &Self) -> bool {
        self.home == candidate.home
            || self.credentials_path == candidate.credentials_path
            || self.refresh_identity == candidate.refresh_identity
            // Code Assist can resolve different requested projects to the same
            // managed quota. A project override does not establish a new login.
            || (self.principal.is_some() && self.principal == candidate.principal)
    }

    /// The enrolled OAuth file supplies identity; ambient Google account and
    /// project caches never participate in a linked profile's selection.
    pub(crate) fn watch_paths(&self) -> Vec<PathBuf> {
        vec![
            self.home.join(".gemini").join("oauth_creds.json"),
            self.credentials_path.clone(),
        ]
    }
}

fn validate_project(project: &str) -> Result<String> {
    let project = project.trim();
    if project.is_empty() || project.len() > 512 || project.chars().any(char::is_control) {
        return Err(CautError::Config(
            "A native Gemini project must be nonempty and contain no control characters".into(),
        ));
    }
    Ok(project.to_owned())
}

fn read_native(home: &Path) -> Option<NativeCredential> {
    if std::env::var("GEMINI_FORCE_ENCRYPTED_FILE_STORAGE").is_ok_and(|value| value == "true")
        || !home.is_absolute()
        || home.canonicalize().ok()?.as_path() != home
        || !home.is_dir()
    {
        return None;
    }
    let source = home.join(".gemini").join("oauth_creds.json");
    let path = source.canonicalize().ok()?;
    // Reject nonregular targets before opening: a native store must be a file,
    // and opening a stream could wait indefinitely before the bounded read.
    if !fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let file = fs::File::open(&path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut content = String::new();
    file.take(MAX_CREDENTIAL_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    if content.len() as u64 > MAX_CREDENTIAL_BYTES
        || source.canonicalize().ok()? != path
        || home.canonicalize().ok()?.as_path() != home
    {
        return None;
    }
    let credentials = Credentials::parse(&content).ok()?;
    let refresh = credentials.refresh_token.as_deref()?;
    let refresh_identity = digest(&json!(["gemini-refresh", refresh]));
    let principal = subject(&credentials).map(|subject| digest(&json!(["google-sub", subject])));
    Some(NativeCredential {
        credentials,
        path,
        principal,
        refresh_identity,
    })
}

fn subject(credentials: &Credentials) -> Option<String> {
    let payload = credentials.id_token.as_deref()?.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    if !matches!(
        claims.get("iss").and_then(Value::as_str),
        Some("accounts.google.com" | "https://accounts.google.com")
    ) {
        return None;
    }
    let subject = claims.get("sub")?.as_str()?.trim();
    (!subject.is_empty()).then(|| subject.to_owned())
}

fn digest(value: &Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_login(home: &Path, access: &str, refresh: &str, user: Option<&str>) {
        fs::create_dir_all(home.join(".gemini")).unwrap();
        let id_token = user.map(|user| {
            let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                json!({"iss": "https://accounts.google.com", "sub": user, "email": "profile@example.com"})
                    .to_string(),
            );
            format!("e30.{claims}.sig")
        });
        fs::write(
            home.join(".gemini/oauth_creds.json"),
            json!({
                "access_token": access, "refresh_token": refresh,
                "id_token": id_token, "expiry_date": 4_102_444_800_000_i64,
                "project_id": "file-project"
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn native_renewal_keeps_identity_and_missing_claims_keep_refresh_binding() {
        let home = tempfile::tempdir().unwrap();
        write_login(home.path(), "first-access", "first-refresh", Some("user-1"));
        let profile = GeminiProfile::link(home.path(), Some("work-project")).unwrap();
        let registered = serde_json::to_string(&profile).unwrap();
        for secret in [
            "first-access",
            "first-refresh",
            "user-1",
            "profile@example.com",
        ] {
            assert!(!registered.contains(secret));
        }
        write_login(home.path(), "next-access", "next-refresh", Some("user-1"));
        let selected: Value = serde_json::from_str(&profile.credential().unwrap()).unwrap();
        assert_eq!(selected["access_token"], "next-access");
        assert_eq!(selected["project_id"], "work-project");
        write_login(home.path(), "without-claims", "first-refresh", None);
        assert!(profile.credential().is_some());
        write_login(home.path(), "other-access", "first-refresh", Some("user-2"));
        assert!(profile.credential().is_none());
        write_login(home.path(), "other-access", "other-refresh", None);
        assert!(profile.credential().is_none());
    }

    #[test]
    fn missing_claims_use_refresh_identity_and_never_borrow_cached_email() {
        let home = tempfile::tempdir().unwrap();
        write_login(home.path(), "first", "refresh", None);
        fs::write(
            home.path().join(".gemini/google_accounts.json"),
            r#"{"active":"unrelated@example.com"}"#,
        )
        .unwrap();
        let profile = GeminiProfile::link(home.path(), None).unwrap();
        write_login(home.path(), "renewed", "refresh", Some("new-claim"));
        let selected: Value = serde_json::from_str(&profile.credential().unwrap()).unwrap();
        assert_eq!(selected["project_id"], "file-project");
        assert!(!selected.to_string().contains("unrelated@example.com"));
        write_login(
            home.path(),
            "unrelated",
            "different-refresh",
            Some("new-claim"),
        );
        assert!(profile.credential().is_none());
    }

    #[test]
    fn login_deduplication_does_not_depend_on_requested_project() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = root.path().join("second");
        write_login(&first, "first-access", "first-refresh", Some("same-user"));
        let enrolled = GeminiProfile::link(&first, Some("first-project")).unwrap();

        write_login(&second, "next-access", "next-refresh", Some("same-user"));
        let same_user = GeminiProfile::link(&second, Some("different-project")).unwrap();
        assert!(enrolled.already_links(&same_user));

        write_login(&second, "next-access", "first-refresh", None);
        let same_refresh = GeminiProfile::link(&second, Some("different-project")).unwrap();
        assert!(enrolled.already_links(&same_refresh));

        write_login(&second, "other-access", "other-refresh", Some("other-user"));
        for project in ["first-project", "different-project"] {
            let independent = GeminiProfile::link(&second, Some(project)).unwrap();
            assert!(!enrolled.already_links(&independent));
        }
    }

    #[test]
    fn native_link_requires_refreshable_user_credentials_and_a_valid_project() {
        let home = tempfile::tempdir().unwrap();
        assert!(GeminiProfile::link(home.path(), None).is_err());
        write_login(home.path(), "access", "refresh", None);
        for invalid in ["", "  ", "a\nb", "a\0b"] {
            assert!(GeminiProfile::link(home.path(), Some(invalid)).is_err());
        }
        let path = home.path().join(".gemini/oauth_creds.json");
        for invalid in [
            "{",
            r#"{"access_token":"access"}"#,
            r#"{"access_token":"access","refresh_token":" "}"#,
            r#"{"type":"service_account","refresh_token":"refresh"}"#,
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(GeminiProfile::link(home.path(), None).is_err());
        }
        fs::rename(&path, home.path().join("invalid-credentials.backup")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(GeminiProfile::link(home.path(), None).is_err());
        let invalid_home = home.path().join("home-is-a-file");
        fs::write(&invalid_home, "not a native home").unwrap();
        assert!(GeminiProfile::link(&invalid_home, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn native_link_rejects_retargeted_files_and_homes_with_the_same_credentials() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let other = root.path().join("other");
        write_login(&home, "access", "refresh", Some("user"));
        write_login(&other, "access", "refresh", Some("user"));
        let profile = GeminiProfile::link(&home, None).unwrap();
        let path = home.join(".gemini/oauth_creds.json");
        fs::rename(&path, home.join(".gemini/original.json")).unwrap();
        symlink(other.join(".gemini/oauth_creds.json"), &path).unwrap();
        assert!(profile.credential().is_none());
        fs::rename(&home, root.path().join("original-home")).unwrap();
        symlink(&other, &home).unwrap();
        assert!(profile.credential().is_none());
    }
}
