//! Hugging Face authentication: token validation, OS-vault persistence and
//! per-request authorization headers.
//!
//! The token is held in memory by [`HuggingFaceAuthStore`] and, when the OS
//! vault is available, persisted through a [`SecretStore`]. It is never part
//! of a serialized status value, a download row or a log line; [`StoredAuth`]
//! and [`HuggingFaceAuthStore`] redact it from `Debug` output.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use moth_core::{EngineError, ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::inspect::{JsonFetcher, now_millis};
use crate::reference::{api_base, is_hugging_face_host, parse_repo_url};

/// Account endpoint used to validate a token and learn its identity.
const WHOAMI_URL: &str = "https://huggingface.co/api/whoami-v2";
/// Credential Manager / Keychain / Secret Service entry name.
const KEYRING_SERVICE: &str = "Moth Download Manager";
const KEYRING_ACCOUNT: &str = "huggingface";
const MIN_TOKEN_LEN: usize = 8;
const MAX_TOKEN_LEN: usize = 512;
const SESSION_ONLY_MESSAGE: &str =
    "OS credential storage is unavailable; this token lasts for this session only.";

/// Authentication state shown by the UI.
///
/// Mirrors the TypeScript `HuggingFaceAuthStatus` shape. The token itself is
/// deliberately absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HuggingFaceAuthStatus {
    pub connected: bool,
    pub username: Option<String>,
    pub token_type: Option<String>,
    /// Unix epoch milliseconds, matching the TypeScript `Date.now()` shape.
    pub validated_at: Option<i64>,
    /// False when the OS vault was unavailable and the token is memory-only.
    pub persisted: bool,
    pub message: Option<String>,
}

/// Result of probing a repository before staging a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HuggingFaceAccessResult {
    pub allowed: bool,
    pub message: String,
}

/// Token and account details handed to a [`SecretStore`].
///
/// `Debug` never prints the token, and the type is deliberately not
/// serializable: only the status shape crosses the IPC boundary.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredAuth {
    token: String,
    username: Option<String>,
    token_type: Option<String>,
    validated_at: Option<i64>,
}

impl StoredAuth {
    /// A token with no account details yet.
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            username: None,
            token_type: None,
            validated_at: None,
        }
    }

    /// Attaches the identity captured when the token was validated.
    pub fn with_identity(
        mut self,
        username: Option<String>,
        token_type: Option<String>,
        validated_at: Option<i64>,
    ) -> Self {
        self.username = username;
        self.token_type = token_type;
        self.validated_at = validated_at;
        self
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    pub fn token_type(&self) -> Option<&str> {
        self.token_type.as_deref()
    }

    pub fn validated_at(&self) -> Option<i64> {
        self.validated_at
    }
}

impl fmt::Debug for StoredAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredAuth")
            .field("token", &"<redacted>")
            .field("username", &self.username)
            .field("token_type", &self.token_type)
            .field("validated_at", &self.validated_at)
            .finish()
    }
}

/// A secret store failure. Messages never contain the secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretStoreError {
    message: String,
}

impl SecretStoreError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SecretStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SecretStoreError {}

/// Persistent storage for the Hugging Face token.
///
/// Implementations must treat the payload as a secret: never log it, never
/// write it anywhere but the OS vault, and report an error instead of silently
/// discarding it.
pub trait SecretStore: Send + Sync {
    /// Returns the saved token and account details, or `None` when nothing was
    /// saved yet.
    fn load(&self) -> Result<Option<StoredAuth>, SecretStoreError>;

    /// Persists the token and account details.
    fn save(&self, auth: &StoredAuth) -> Result<(), SecretStoreError>;

    /// Removes the saved token. Clearing an empty store is not an error.
    fn clear(&self) -> Result<(), SecretStoreError>;
}

/// In-memory [`SecretStore`] for tests and for the memory-only fallback.
///
/// Clones share the same slot, so a test can inspect what the auth store wrote.
#[derive(Debug, Clone)]
pub struct MemorySecretStore {
    saved: Arc<Mutex<Option<StoredAuth>>>,
    available: bool,
}

impl MemorySecretStore {
    pub fn new() -> Self {
        Self {
            saved: Arc::new(Mutex::new(None)),
            available: true,
        }
    }

    /// A store that behaves like an unavailable OS vault: every operation
    /// fails, so the auth store must keep the token in memory only.
    pub fn unavailable() -> Self {
        Self {
            available: false,
            ..Self::new()
        }
    }

    /// The saved payload, for assertions in tests.
    pub fn saved(&self) -> Option<StoredAuth> {
        self.lock().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Option<StoredAuth>> {
        self.saved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Default for MemorySecretStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretStore for MemorySecretStore {
    fn load(&self) -> Result<Option<StoredAuth>, SecretStoreError> {
        if !self.available {
            return Err(SecretStoreError::new("credential storage unavailable"));
        }
        Ok(self.saved())
    }

    fn save(&self, auth: &StoredAuth) -> Result<(), SecretStoreError> {
        if !self.available {
            return Err(SecretStoreError::new("credential storage unavailable"));
        }
        *self.lock() = Some(auth.clone());
        Ok(())
    }

    fn clear(&self) -> Result<(), SecretStoreError> {
        if !self.available {
            return Err(SecretStoreError::new("credential storage unavailable"));
        }
        *self.lock() = None;
        Ok(())
    }
}

/// OS credential vault backed by the `keyring` crate: Windows Credential
/// Manager, macOS Keychain or Linux Secret Service.
#[derive(Debug, Clone, Copy, Default)]
pub struct KeyringSecretStore;

impl KeyringSecretStore {
    pub fn new() -> Self {
        Self
    }

    fn entry(&self) -> Result<keyring::Entry, SecretStoreError> {
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
            .map_err(|error| SecretStoreError::new(format!("Hugging Face token vault: {error}")))
    }
}

/// The one value written to the vault. Kept private so the token cannot be
/// serialized through the public API.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedAuth {
    token: String,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    token_type: Option<String>,
    #[serde(default)]
    validated_at: Option<i64>,
}

impl SecretStore for KeyringSecretStore {
    fn load(&self) -> Result<Option<StoredAuth>, SecretStoreError> {
        match self.entry()?.get_password() {
            Ok(secret) => {
                let persisted: PersistedAuth = serde_json::from_str(&secret).map_err(|_| {
                    SecretStoreError::new("Hugging Face token vault entry is unreadable")
                })?;
                Ok(Some(StoredAuth::new(persisted.token).with_identity(
                    persisted.username,
                    persisted.token_type,
                    persisted.validated_at,
                )))
            }
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(SecretStoreError::new(format!(
                "Hugging Face token vault: {error}"
            ))),
        }
    }

    fn save(&self, auth: &StoredAuth) -> Result<(), SecretStoreError> {
        let persisted = PersistedAuth {
            token: auth.token.clone(),
            username: auth.username.clone(),
            token_type: auth.token_type.clone(),
            validated_at: auth.validated_at,
        };
        let secret = serde_json::to_string(&persisted).map_err(|_| {
            SecretStoreError::new("Hugging Face token vault entry could not be encoded")
        })?;
        self.entry()?
            .set_password(&secret)
            .map_err(|error| SecretStoreError::new(format!("Hugging Face token vault: {error}")))
    }

    fn clear(&self) -> Result<(), SecretStoreError> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(SecretStoreError::new(format!(
                "Hugging Face token vault: {error}"
            ))),
        }
    }
}

#[derive(Default)]
struct AuthState {
    token: Option<String>,
    username: Option<String>,
    token_type: Option<String>,
    validated_at: Option<i64>,
    persisted: bool,
}

impl AuthState {
    fn status(&self) -> HuggingFaceAuthStatus {
        let connected = self.token.is_some();
        HuggingFaceAuthStatus {
            connected,
            username: self.username.clone(),
            token_type: self.token_type.clone(),
            validated_at: self.validated_at,
            persisted: connected && self.persisted,
            message: if !connected || self.persisted {
                None
            } else {
                Some(SESSION_ONLY_MESSAGE.to_string())
            },
        }
    }
}

/// Hugging Face token holder used by the main process.
///
/// The token stays in this object; callers receive either a status snapshot
/// (never the token) or a per-request header map built by [`Self::auth_headers`].
pub struct HuggingFaceAuthStore<S: SecretStore> {
    store: S,
    state: Mutex<AuthState>,
}

impl<S: SecretStore> HuggingFaceAuthStore<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            state: Mutex::new(AuthState::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, AuthState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Restores a saved token. A missing or unavailable vault is not an error:
    /// the store simply stays disconnected or memory-only.
    pub fn load(&self) -> HuggingFaceAuthStatus {
        let loaded = self.store.load();
        let mut state = self.lock();
        match loaded {
            Ok(Some(auth)) => {
                state.token = Some(auth.token);
                state.username = auth.username;
                state.token_type = auth.token_type;
                state.validated_at = auth.validated_at;
                state.persisted = true;
            }
            Ok(None) => {}
            Err(_) => state.persisted = false,
        }
        state.status()
    }

    /// Current authentication state.
    pub fn status(&self) -> HuggingFaceAuthStatus {
        self.lock().status()
    }

    /// The raw token, for callers that must pass it to a transport directly.
    ///
    /// Prefer [`Self::auth_headers`], which also enforces the host check.
    pub fn get_token(&self) -> Option<String> {
        self.lock().token.clone()
    }

    /// Validates a token against the account API and stores it.
    ///
    /// Invalid or malformed tokens are rejected before anything is persisted.
    /// When the OS vault is unavailable the token is kept in memory and the
    /// returned status has `persisted: false`.
    pub async fn connect<F: JsonFetcher>(
        &self,
        raw_token: &str,
        fetcher: &F,
    ) -> Result<HuggingFaceAuthStatus, EngineError> {
        let token = raw_token.trim();
        if !token_shape_is_valid(token) {
            return Err(EngineError::new(
                ErrorCode::PreconditionFailed,
                "Paste a valid Hugging Face access token",
            ));
        }
        let identity = validate_token(fetcher, token).await?;
        let auth = StoredAuth::new(token).with_identity(
            Some(identity.username),
            Some(identity.token_type),
            Some(now_millis()),
        );
        let persisted = self.store.save(&auth).is_ok();
        let mut state = self.lock();
        state.token = Some(auth.token);
        state.username = auth.username;
        state.token_type = auth.token_type;
        state.validated_at = auth.validated_at;
        state.persisted = persisted;
        Ok(state.status())
    }

    /// Forgets the token in memory and removes it from the vault.
    pub fn disconnect(&self) -> HuggingFaceAuthStatus {
        let _ = self.store.clear();
        let mut state = self.lock();
        *state = AuthState::default();
        state.status()
    }

    /// `Authorization` header for a Hugging Face request, or `None`.
    ///
    /// The token is only attached when the URL host is `huggingface.co` or
    /// `www.huggingface.co` - the same rule used by repository URL parsing.
    /// Signed CDN hosts therefore never receive it.
    pub fn auth_headers(&self, url: &str) -> Option<BTreeMap<String, String>> {
        let token = self.get_token()?;
        let parsed = Url::parse(url.trim()).ok()?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return None;
        }
        if !is_hugging_face_host(parsed.host_str()?) {
            return None;
        }
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        Some(headers)
    }

    /// Probes the repository metadata endpoint to catch a permission failure
    /// before a batch of downloads is staged.
    ///
    /// A 401/403 means the token cannot read the repository (missing or
    /// unaccepted gating); anything else is reported with its HTTP status.
    pub async fn check_access<F: JsonFetcher>(
        &self,
        url: &str,
        fetcher: &F,
    ) -> HuggingFaceAccessResult {
        let Some(repo_ref) = parse_repo_url(url) else {
            return HuggingFaceAccessResult {
                allowed: false,
                message: "Not a Hugging Face model or dataset URL".to_string(),
            };
        };
        let token = self.get_token();
        let response = match fetcher
            .fetch_json(&api_base(&repo_ref), token.as_deref())
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return HuggingFaceAccessResult {
                    allowed: false,
                    message: error.message,
                };
            }
        };
        match response.status {
            200..=299 => HuggingFaceAccessResult {
                allowed: true,
                message: "Hugging Face repository access confirmed.".to_string(),
            },
            401 => HuggingFaceAccessResult {
                allowed: false,
                message: "Hugging Face requires a valid token for this repository."
                    .to_string(),
            },
            403 => HuggingFaceAccessResult {
                allowed: false,
                message:
                    "Hugging Face denied access; accept the repository conditions with this account."
                        .to_string(),
            },
            404 => HuggingFaceAccessResult {
                allowed: false,
                message: "Hugging Face repository not found.".to_string(),
            },
            status => HuggingFaceAccessResult {
                allowed: false,
                message: format!("Hugging Face returned HTTP {status}"),
            },
        }
    }
}

impl<S: SecretStore> fmt::Debug for HuggingFaceAuthStore<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("HuggingFaceAuthStore")
            .field("connected", &state.token.is_some())
            .field("username", &state.username)
            .field("token_type", &state.token_type)
            .field("validated_at", &state.validated_at)
            .field("persisted", &state.persisted)
            .finish_non_exhaustive()
    }
}

struct Identity {
    username: String,
    token_type: String,
}

fn token_shape_is_valid(token: &str) -> bool {
    (MIN_TOKEN_LEN..=MAX_TOKEN_LEN).contains(&token.len())
        && !token.chars().any(char::is_whitespace)
}

/// Calls `whoami-v2` and extracts the account name and token role.
async fn validate_token<F: JsonFetcher>(fetcher: &F, token: &str) -> Result<Identity, EngineError> {
    let response = fetcher.fetch_json(WHOAMI_URL, Some(token)).await?;
    if !(200..=299).contains(&response.status) {
        let message = if response.status == 401 {
            "Hugging Face rejected this token".to_string()
        } else {
            format!("Hugging Face returned HTTP {}", response.status)
        };
        return Err(EngineError::new(ErrorCode::PreconditionFailed, message)
            .with_http_status(response.status));
    }
    let body = response.body.unwrap_or(Value::Null);
    // Same precedence as the TypeScript store: the first non-null field wins,
    // and a non-string value is an error rather than a fallthrough.
    let raw_name = ["name", "preferred_username", "user"]
        .iter()
        .find_map(|key| body.get(*key).filter(|value| !value.is_null()));
    let username = raw_name
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            EngineError::new(
                ErrorCode::PreconditionFailed,
                "Hugging Face token has no account name",
            )
        })?;
    let token_type = body
        .get("auth")
        .and_then(|auth| auth.get("accessToken"))
        .and_then(|access| access.get("role"))
        .and_then(Value::as_str)
        .or_else(|| body.get("type").and_then(Value::as_str))
        .unwrap_or("unknown");
    Ok(Identity {
        username: username.to_string(),
        token_type: token_type.to_string(),
    })
}
