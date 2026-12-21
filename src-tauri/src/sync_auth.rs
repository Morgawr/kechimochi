//! AichiMochi account authentication (Firebase Auth, email + password).
//!
//! All calls go to the Firebase Auth REST API with `reqwest`, so the same code
//! runs on desktop, Android and iOS without a native Firebase SDK. The signed-in
//! session (refresh token + cached ID token) lives in the OS secure store
//! (macOS/iOS Keychain, Windows Credential Manager, Linux Secret Service).

use std::fs::{self, File};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use futures::StreamExt;
use keyring::{Entry, Error as KeyringError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::sync_state;

const DEFAULT_IDENTITY_BASE_URL: &str = "https://identitytoolkit.googleapis.com/v1";
const DEFAULT_TOKEN_BASE_URL: &str = "https://securetoken.googleapis.com/v1";
const DEFAULT_FIRESTORE_BASE_URL: &str = "https://firestore.googleapis.com/v1";

const ENV_API_KEY: &str = "KECHIMOCHI_FIREBASE_API_KEY";
const ENV_PROJECT_ID: &str = "KECHIMOCHI_FIREBASE_PROJECT_ID";
const ENV_AUTH_EMULATOR_HOST: &str = "FIREBASE_AUTH_EMULATOR_HOST";
const ENV_FIRESTORE_EMULATOR_HOST: &str = "FIRESTORE_EMULATOR_HOST";
const ENV_TEST_TOKEN_STORE_PATH: &str = "KECHIMOCHI_SYNC_TEST_TOKEN_STORE_PATH";

const TOKEN_STORE_SERVICE: &str = "kechimochi.firebase-auth";
const TOKEN_STORE_ACCOUNT: &str = "session";
const ANDROID_TOKEN_STORE_FILE: &str = "auth_session.json";
const ID_TOKEN_EXPIRY_SAFETY_MARGIN_SECS: i64 = 120;
const AUTH_HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const AUTH_HTTP_REQUEST_TIMEOUT_SECS: u64 = 60;
const MAX_AUTH_RESPONSE_BYTES: usize = 1024 * 1024;
const MIN_PASSWORD_LENGTH: usize = 8;
const APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

/// Where the Firebase project lives. The API key is not a secret: Firebase
/// security rules, keyed on the signed-in user's uid, protect the data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirebaseConfig {
    pub api_key: String,
    pub project_id: String,
    pub identity_base_url: String,
    pub token_base_url: String,
    pub firestore_base_url: String,
}

impl FirebaseConfig {
    /// Production endpoints for the given project.
    pub fn new(api_key: &str, project_id: &str) -> Self {
        Self {
            api_key: api_key.to_string(),
            project_id: project_id.to_string(),
            identity_base_url: DEFAULT_IDENTITY_BASE_URL.to_string(),
            token_base_url: DEFAULT_TOKEN_BASE_URL.to_string(),
            firestore_base_url: DEFAULT_FIRESTORE_BASE_URL.to_string(),
        }
    }

    /// Endpoints of a local Firebase Emulator Suite. The emulators accept any
    /// API key; a `demo-` project id keeps them from touching real resources.
    pub fn for_emulators(project_id: &str, auth_host: &str, firestore_host: &str) -> Self {
        Self {
            api_key: "emulator-api-key".to_string(),
            project_id: project_id.to_string(),
            identity_base_url: format!("http://{auth_host}/identitytoolkit.googleapis.com/v1"),
            token_base_url: format!("http://{auth_host}/securetoken.googleapis.com/v1"),
            firestore_base_url: format!("http://{firestore_host}/v1"),
        }
    }

    /// Build-time values (from `.env.local`, injected by `build.rs`), each
    /// overridable at run time, plus the standard Firebase emulator host
    /// variables for local testing.
    pub fn from_env() -> Result<Self, String> {
        let api_key = runtime_or_bundled(
            ENV_API_KEY,
            option_env!("KECHIMOCHI_BUNDLED_FIREBASE_API_KEY"),
        );
        let project_id = runtime_or_bundled(
            ENV_PROJECT_ID,
            option_env!("KECHIMOCHI_BUNDLED_FIREBASE_PROJECT_ID"),
        );

        Self::resolve(
            api_key,
            project_id,
            non_empty_env(ENV_AUTH_EMULATOR_HOST),
            non_empty_env(ENV_FIRESTORE_EMULATOR_HOST),
        )
    }

    fn resolve(
        api_key: Option<String>,
        project_id: Option<String>,
        auth_emulator: Option<String>,
        firestore_emulator: Option<String>,
    ) -> Result<Self, String> {
        match (&auth_emulator, &firestore_emulator) {
            (Some(auth), Some(firestore)) => {
                let project_id = project_id.unwrap_or_else(|| "demo-kechimochi".to_string());
                return Ok(Self::for_emulators(&project_id, auth, firestore));
            }
            // Half an emulator setup must not quietly talk to the real project.
            (Some(_), None) | (None, Some(_)) => {
                return Err(format!(
                    "Only one Firebase emulator host is set. Set both {ENV_AUTH_EMULATOR_HOST} and {ENV_FIRESTORE_EMULATOR_HOST}, or neither."
                ));
            }
            (None, None) => {}
        }

        let (Some(api_key), Some(project_id)) = (api_key, project_id) else {
            return Err(
                "Cloud sync is not configured in this build (missing Firebase API key or project id)."
                    .to_string(),
            );
        };
        Ok(Self::new(&api_key, &project_id))
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn runtime_or_bundled(key: &str, bundled: Option<&'static str>) -> Option<String> {
    non_empty_env(key).or_else(|| {
        bundled
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

/// What is kept in memory (and file stores) for the signed-in account.
///
/// The OS keyring only persists [`PersistedAuthSession`] (without the
/// short-lived ID token) so the secret stays well under Windows Credential
/// Manager's 2,560-byte (1,280 UTF-16 code units) limit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredAuthSession {
    pub uid: String,
    pub email: String,
    pub refresh_token: String,
    #[serde(default)]
    pub id_token: Option<String>,
    #[serde(default)]
    pub id_token_expires_at: Option<String>,
    #[serde(default)]
    pub email_verified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedAuthSession {
    uid: String,
    email: String,
    refresh_token: String,
    #[serde(default)]
    email_verified: bool,
}

impl From<&StoredAuthSession> for PersistedAuthSession {
    fn from(session: &StoredAuthSession) -> Self {
        Self {
            uid: session.uid.clone(),
            email: session.email.clone(),
            refresh_token: session.refresh_token.clone(),
            email_verified: session.email_verified,
        }
    }
}

impl From<PersistedAuthSession> for StoredAuthSession {
    fn from(persisted: PersistedAuthSession) -> Self {
        Self {
            uid: persisted.uid,
            email: persisted.email,
            refresh_token: persisted.refresh_token,
            id_token: None,
            id_token_expires_at: None,
            email_verified: persisted.email_verified,
        }
    }
}

fn serialize_persisted_session(session: &StoredAuthSession) -> Result<String, String> {
    serde_json::to_string(&PersistedAuthSession::from(session)).map_err(|e| e.to_string())
}

fn deserialize_persisted_session(raw: &str) -> Result<StoredAuthSession, String> {
    serde_json::from_str::<PersistedAuthSession>(raw)
        .map(StoredAuthSession::from)
        .map_err(|e| e.to_string())
}

/// What the frontend sees about the signed-in account.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AuthSession {
    pub device_id: String,
    pub uid: String,
    pub email: String,
    pub email_verified: bool,
}

pub trait SecureTokenStore: Send + Sync {
    fn load_session(&self) -> Result<Option<StoredAuthSession>, String>;
    fn save_session(&self, session: &StoredAuthSession) -> Result<(), String>;
    fn clear_session(&self) -> Result<(), String>;
}

#[derive(Debug, Clone)]
pub struct OsSecureTokenStore {
    service: String,
    account: String,
}

#[derive(Debug, Clone)]
pub struct FileSecureTokenStore {
    path: PathBuf,
}

impl Default for OsSecureTokenStore {
    fn default() -> Self {
        Self {
            service: TOKEN_STORE_SERVICE.to_string(),
            account: TOKEN_STORE_ACCOUNT.to_string(),
        }
    }
}

impl FileSecureTokenStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn from_env() -> Option<Self> {
        non_empty_env(ENV_TEST_TOKEN_STORE_PATH)
            .map(PathBuf::from)
            .map(Self::new)
    }
}

fn in_process_session_cache() -> &'static Mutex<Option<StoredAuthSession>> {
    static SESSION_CACHE: OnceLock<Mutex<Option<StoredAuthSession>>> = OnceLock::new();
    SESSION_CACHE.get_or_init(|| Mutex::new(None))
}

impl SecureTokenStore for OsSecureTokenStore {
    fn load_session(&self) -> Result<Option<StoredAuthSession>, String> {
        let mut cache = in_process_session_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(session) = cache.clone() {
            return Ok(Some(session));
        }

        let parsed = load_secret(&self.service, &self.account)?
            .map(|raw| deserialize_persisted_session(&raw))
            .transpose()?;
        if let Some(session) = parsed.clone() {
            *cache = Some(session);
        }
        Ok(parsed)
    }

    fn save_session(&self, session: &StoredAuthSession) -> Result<(), String> {
        let mut cache = in_process_session_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let secret = serialize_persisted_session(session)?;
        save_secret(&self.service, &self.account, &secret)?;
        *cache = Some(session.clone());
        Ok(())
    }

    fn clear_session(&self) -> Result<(), String> {
        let mut cache = in_process_session_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        delete_secret(&self.service, &self.account)?;
        *cache = None;
        Ok(())
    }
}

fn file_token_store_mutex() -> &'static Mutex<()> {
    static FILE_STORE_MUTEX: OnceLock<Mutex<()>> = OnceLock::new();
    FILE_STORE_MUTEX.get_or_init(|| Mutex::new(()))
}

fn atomic_write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| e.to_string())?;
    temp.write_all(bytes).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(path).map_err(|e| e.error.to_string())?;
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
    Ok(())
}

pub fn android_token_store_path(app_dir: &Path) -> PathBuf {
    app_dir.join(ANDROID_TOKEN_STORE_FILE)
}

impl SecureTokenStore for FileSecureTokenStore {
    fn load_session(&self) -> Result<Option<StoredAuthSession>, String> {
        let _guard = file_token_store_mutex()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&self.path).map_err(|e| e.to_string())?;
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| e.to_string())
    }

    fn save_session(&self, session: &StoredAuthSession) -> Result<(), String> {
        let _guard = file_token_store_mutex()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let raw = serde_json::to_string(session).map_err(|e| e.to_string())?;
        atomic_write_private_file(&self.path, raw.as_bytes())
    }

    fn clear_session(&self) -> Result<(), String> {
        let _guard = file_token_store_mutex()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }
}

pub fn default_secure_token_store(app_dir: &Path) -> Box<dyn SecureTokenStore> {
    if let Some(store) = FileSecureTokenStore::from_env() {
        return Box::new(store);
    }
    // `keyring` has no Android backend and falls back to an in-memory mock
    // store, so Android persists the session atomically inside its sandboxed
    // app-private data directory instead.
    #[cfg(target_os = "android")]
    {
        Box::new(FileSecureTokenStore::new(android_token_store_path(app_dir)))
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app_dir;
        Box::new(OsSecureTokenStore::default())
    }
}

// ── Account operations ──────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct PasswordAuthResponse {
    #[serde(rename = "localId")]
    local_id: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(rename = "idToken")]
    id_token: String,
    #[serde(rename = "refreshToken")]
    refresh_token: String,
    #[serde(rename = "expiresIn")]
    expires_in: String,
}

#[derive(Debug, Deserialize)]
struct RefreshTokenResponse {
    id_token: String,
    refresh_token: String,
    expires_in: String,
    user_id: String,
}

#[derive(Debug, Deserialize)]
struct LookupResponse {
    #[serde(default)]
    users: Vec<LookupUser>,
}

#[derive(Debug, Deserialize)]
struct LookupUser {
    #[serde(default)]
    email: Option<String>,
    #[serde(default, rename = "emailVerified")]
    email_verified: bool,
}

/// Errors from the Firebase Auth API. `SessionRevoked` means the stored
/// refresh token can never work again and the user has to sign in again.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthApiError {
    Api(String),
    SessionRevoked(String),
    Transport(String),
}

impl From<AuthApiError> for String {
    fn from(error: AuthApiError) -> Self {
        match error {
            AuthApiError::Api(message)
            | AuthApiError::SessionRevoked(message)
            | AuthApiError::Transport(message) => message,
        }
    }
}

pub fn validate_credentials(email: &str, password: &str) -> Result<(), String> {
    let email = email.trim();
    if email.is_empty() || !email.contains('@') {
        return Err("Enter a valid email address.".to_string());
    }
    if password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(format!(
            "Passwords need at least {MIN_PASSWORD_LENGTH} characters."
        ));
    }
    Ok(())
}

pub async fn sign_up(
    config: &FirebaseConfig,
    token_store: &dyn SecureTokenStore,
    email: &str,
    password: &str,
) -> Result<StoredAuthSession, String> {
    validate_credentials(email, password)?;
    let response: PasswordAuthResponse = post_identity(
        config,
        "accounts:signUp",
        &json!({ "email": email.trim(), "password": password, "returnSecureToken": true }),
    )
    .await?;
    let session = session_from_password_response(response, email, false)?;
    token_store.save_session(&session)?;
    // Best effort: the account works without a verified address.
    let _ = send_email_verification(config, &session).await;
    Ok(session)
}

pub async fn sign_in(
    config: &FirebaseConfig,
    token_store: &dyn SecureTokenStore,
    email: &str,
    password: &str,
) -> Result<StoredAuthSession, String> {
    if email.trim().is_empty() || password.is_empty() {
        return Err("Enter your email address and password.".to_string());
    }
    let response: PasswordAuthResponse = post_identity(
        config,
        "accounts:signInWithPassword",
        &json!({ "email": email.trim(), "password": password, "returnSecureToken": true }),
    )
    .await?;
    let mut session = session_from_password_response(response, email, false)?;
    if let Some(id_token) = session.id_token.clone() {
        if let Ok(user) = lookup_user(config, &id_token).await {
            session.email_verified = user.email_verified;
            if let Some(email) = user.email {
                session.email = email;
            }
        }
    }
    token_store.save_session(&session)?;
    Ok(session)
}

pub async fn send_password_reset(config: &FirebaseConfig, email: &str) -> Result<(), String> {
    if email.trim().is_empty() {
        return Err("Enter your email address.".to_string());
    }
    let _: Value = post_identity(
        config,
        "accounts:sendOobCode",
        &json!({ "requestType": "PASSWORD_RESET", "email": email.trim() }),
    )
    .await?;
    Ok(())
}

async fn send_email_verification(
    config: &FirebaseConfig,
    session: &StoredAuthSession,
) -> Result<(), String> {
    let Some(id_token) = session.id_token.as_deref() else {
        return Ok(());
    };
    let _: Value = post_identity(
        config,
        "accounts:sendOobCode",
        &json!({ "requestType": "VERIFY_EMAIL", "idToken": id_token }),
    )
    .await?;
    Ok(())
}

async fn lookup_user(config: &FirebaseConfig, id_token: &str) -> Result<LookupUser, String> {
    let response: LookupResponse =
        post_identity(config, "accounts:lookup", &json!({ "idToken": id_token })).await?;
    response
        .users
        .into_iter()
        .next()
        .ok_or_else(|| "AichiMochi account not found.".to_string())
}

/// A valid ID token and the uid it belongs to, refreshing the stored session
/// when the cached token is missing or about to expire. A refresh token that
/// Firebase rejects for good (account deleted or disabled, password changed)
/// signs this device out.
pub async fn get_valid_id_token(
    config: &FirebaseConfig,
    token_store: &dyn SecureTokenStore,
) -> Result<(String, String), String> {
    let session = token_store
        .load_session()?
        .ok_or_else(|| "Sign in to your AichiMochi account to use cloud sync.".to_string())?;
    if let (Some(id_token), true) = (session.id_token.clone(), id_token_is_fresh(&session)) {
        return Ok((id_token, session.uid));
    }

    match refresh_session(config, &session).await {
        Ok(refreshed) => {
            token_store.save_session(&refreshed)?;
            let id_token = refreshed
                .id_token
                .clone()
                .ok_or_else(|| "Firebase did not return an ID token.".to_string())?;
            Ok((id_token, refreshed.uid))
        }
        Err(AuthApiError::SessionRevoked(message)) => {
            token_store.clear_session()?;
            Err(format!("{message} Please sign in again."))
        }
        Err(error) => Err(error.into()),
    }
}

/// Drops any cached ID token (keeping the refresh token intact) and fetches a
/// fresh ID token from Firebase. Used when Firestore rejects a cached token
/// with HTTP 401. Does not acquire the sync lock.
pub async fn force_refresh_id_token(
    config: &FirebaseConfig,
    token_store: &dyn SecureTokenStore,
) -> Result<(String, String), String> {
    let mut session = token_store
        .load_session()?
        .ok_or_else(|| "Sign in to your AichiMochi account to use cloud sync.".to_string())?;
    session.id_token = None;
    session.id_token_expires_at = None;
    token_store.save_session(&session)?;
    get_valid_id_token(config, token_store).await
}

async fn refresh_session(
    config: &FirebaseConfig,
    session: &StoredAuthSession,
) -> Result<StoredAuthSession, AuthApiError> {
    let url = format!(
        "{}/token?key={}",
        config.token_base_url.trim_end_matches('/'),
        config.api_key
    );
    let client = build_http_client().map_err(AuthApiError::Transport)?;
    let response = client
        .post(url)
        .form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", session.refresh_token.as_str()),
        ])
        .send()
        .await
        .map_err(|e| AuthApiError::Transport(format!("Could not reach Firebase: {e}")))?;
    let refreshed: RefreshTokenResponse = read_auth_response(response).await?;
    if refreshed.user_id != session.uid {
        return Err(AuthApiError::SessionRevoked(
            "The stored session belongs to a different account.".to_string(),
        ));
    }
    Ok(StoredAuthSession {
        uid: session.uid.clone(),
        email: session.email.clone(),
        refresh_token: refreshed.refresh_token,
        id_token: Some(refreshed.id_token),
        id_token_expires_at: Some(compute_expiry_timestamp(&refreshed.expires_in)),
        email_verified: session.email_verified,
    })
}

/// Deletes the Firebase Auth account. Firebase requires a recent sign-in for
/// this, so the password is checked again first. The caller removes the
/// account's cloud data before calling this, while the token still works.
/// Deletes the Firebase account. `fresh` must come from [`reauthenticate`]
/// just before, so the password was checked and the ID token is recent.
pub async fn delete_account(
    config: &FirebaseConfig,
    token_store: &dyn SecureTokenStore,
    fresh: &StoredAuthSession,
) -> Result<(), String> {
    let id_token = fresh
        .id_token
        .as_deref()
        .ok_or_else(|| "Firebase did not return an ID token.".to_string())?;
    let _: Value =
        post_identity(config, "accounts:delete", &json!({ "idToken": id_token })).await?;
    token_store.clear_session()?;
    Ok(())
}

/// Re-checks the password and returns a fresh ID token, for destructive
/// operations (account deletion) that must not run on a stale session.
pub async fn reauthenticate(
    config: &FirebaseConfig,
    token_store: &dyn SecureTokenStore,
    password: &str,
) -> Result<StoredAuthSession, String> {
    let session = token_store
        .load_session()?
        .ok_or_else(|| "You are not signed in.".to_string())?;
    sign_in(config, token_store, &session.email, password).await
}

pub fn build_auth_session(
    app_dir: &Path,
    token_store: &dyn SecureTokenStore,
) -> Result<Option<AuthSession>, String> {
    let Some(session) = token_store.load_session()? else {
        return Ok(None);
    };
    Ok(Some(AuthSession {
        device_id: sync_state::get_or_create_device_id(app_dir)?,
        uid: session.uid,
        email: session.email,
        email_verified: session.email_verified,
    }))
}

pub fn load_account_email(token_store: &dyn SecureTokenStore) -> Result<Option<String>, String> {
    Ok(token_store.load_session()?.map(|session| session.email))
}

pub fn load_account_uid(token_store: &dyn SecureTokenStore) -> Result<Option<String>, String> {
    Ok(token_store.load_session()?.map(|session| session.uid))
}

pub fn has_session(token_store: &dyn SecureTokenStore) -> Result<bool, String> {
    Ok(token_store.load_session()?.is_some())
}

/// Signs this device out and forgets its link to the cloud profile. Local
/// data is kept.
pub fn sign_out(app_dir: &Path, token_store: &dyn SecureTokenStore) -> Result<(), String> {
    let _sync_guard = sync_state::acquire_sync_lock(app_dir)?;
    sign_out_locked(app_dir, token_store)
}

pub(crate) fn sign_out_locked(
    app_dir: &Path,
    token_store: &dyn SecureTokenStore,
) -> Result<(), String> {
    token_store.clear_session()?;
    sync_state::clear_sync_runtime_files(app_dir)?;
    Ok(())
}

// ── HTTP helpers ────────────────────────────────────────────────────────────

fn session_from_password_response(
    response: PasswordAuthResponse,
    fallback_email: &str,
    email_verified: bool,
) -> Result<StoredAuthSession, String> {
    if response.local_id.trim().is_empty() {
        return Err("Firebase returned an account without an id.".to_string());
    }
    Ok(StoredAuthSession {
        uid: response.local_id,
        email: response
            .email
            .filter(|email| !email.trim().is_empty())
            .unwrap_or_else(|| fallback_email.trim().to_string()),
        refresh_token: response.refresh_token,
        id_token: Some(response.id_token),
        id_token_expires_at: Some(compute_expiry_timestamp(&response.expires_in)),
        email_verified,
    })
}

async fn post_identity<T: for<'de> Deserialize<'de>>(
    config: &FirebaseConfig,
    method: &str,
    body: &Value,
) -> Result<T, String> {
    let url = format!(
        "{}/{method}?key={}",
        config.identity_base_url.trim_end_matches('/'),
        config.api_key
    );
    let client = build_http_client()?;
    let response = client
        .post(url)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("Could not reach Firebase: {e}"))?;
    read_auth_response(response).await.map_err(String::from)
}

async fn read_auth_response<T: for<'de> Deserialize<'de>>(
    response: reqwest::Response,
) -> Result<T, AuthApiError> {
    let status = response.status();
    let bytes = read_bounded(response)
        .await
        .map_err(AuthApiError::Transport)?;
    if status.is_success() {
        return serde_json::from_slice(&bytes)
            .map_err(|e| AuthApiError::Transport(format!("Unexpected Firebase response: {e}")));
    }
    let code = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("HTTP {status}"));
    Err(map_auth_error_code(&code))
}

fn map_auth_error_code(code: &str) -> AuthApiError {
    // Firebase sends e.g. "WEAK_PASSWORD : Password should be at least 6 characters".
    let key = code.split([' ', ':']).next().unwrap_or(code);
    let api = |message: &str| AuthApiError::Api(message.to_string());
    let revoked = |message: &str| AuthApiError::SessionRevoked(message.to_string());
    match key {
        "EMAIL_EXISTS" => api("An account with this email address already exists."),
        "EMAIL_NOT_FOUND" | "INVALID_PASSWORD" | "INVALID_LOGIN_CREDENTIALS" => {
            api("The email address or password is incorrect.")
        }
        "INVALID_EMAIL" | "MISSING_EMAIL" => api("Enter a valid email address."),
        "MISSING_PASSWORD" => api("Enter your password."),
        "WEAK_PASSWORD" => api("Choose a stronger password."),
        "TOO_MANY_ATTEMPTS_TRY_LATER" => {
            api("Too many attempts. Wait a few minutes and try again.")
        }
        "OPERATION_NOT_ALLOWED" | "PASSWORD_LOGIN_DISABLED" | "CONFIGURATION_NOT_FOUND" => {
            api("Email sign-in is not enabled for this Firebase project.")
        }
        "CREDENTIAL_TOO_OLD_LOGIN_AGAIN" => api("Please sign in again and retry."),
        "USER_DISABLED" => revoked("This account has been disabled."),
        "USER_NOT_FOUND" => revoked("This account no longer exists."),
        "TOKEN_EXPIRED" | "INVALID_REFRESH_TOKEN" | "INVALID_ID_TOKEN" => {
            revoked("Your session has expired.")
        }
        _ => api(&format!("Firebase sign-in failed ({code}).")),
    }
}

fn build_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(APP_USER_AGENT)
        .connect_timeout(Duration::from_secs(AUTH_HTTP_CONNECT_TIMEOUT_SECS))
        .timeout(Duration::from_secs(AUTH_HTTP_REQUEST_TIMEOUT_SECS))
        .build()
        .map_err(|e| e.to_string())
}

async fn read_bounded(response: reqwest::Response) -> Result<Vec<u8>, String> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        if bytes.len() + chunk.len() > MAX_AUTH_RESPONSE_BYTES {
            return Err("Firebase response was unexpectedly large.".to_string());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn compute_expiry_timestamp(expires_in: &str) -> String {
    let seconds = expires_in.trim().parse::<i64>().unwrap_or(3600).max(0);
    (Utc::now() + ChronoDuration::seconds(seconds)).to_rfc3339()
}

fn id_token_is_fresh(session: &StoredAuthSession) -> bool {
    session
        .id_token_expires_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|expires_at| {
            expires_at.with_timezone(&Utc)
                > Utc::now() + ChronoDuration::seconds(ID_TOKEN_EXPIRY_SAFETY_MARGIN_SECS)
        })
        .unwrap_or(false)
}

fn save_secret(service: &str, account: &str, secret: &str) -> Result<(), String> {
    keyring_entry(service, account)?
        .set_password(secret)
        .map_err(keyring_error_message)
}

fn load_secret(service: &str, account: &str) -> Result<Option<String>, String> {
    match keyring_entry(service, account)?.get_password() {
        Ok(secret) if secret.is_empty() => Ok(None),
        Ok(secret) => Ok(Some(secret)),
        Err(KeyringError::NoEntry) => Ok(None),
        Err(err) => Err(keyring_error_message(err)),
    }
}

fn delete_secret(service: &str, account: &str) -> Result<(), String> {
    match keyring_entry(service, account)?.delete_credential() {
        Ok(()) | Err(KeyringError::NoEntry) => Ok(()),
        Err(err) => Err(keyring_error_message(err)),
    }
}

fn keyring_entry(service: &str, account: &str) -> Result<Entry, String> {
    Entry::new(service, account).map_err(keyring_error_message)
}

fn keyring_error_message(error: KeyringError) -> String {
    match error {
        KeyringError::NoStorageAccess(_) | KeyringError::NoEntry => error.to_string(),
        other => format!("Secure token storage failed: {other}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn half_an_emulator_setup_is_refused_instead_of_using_production() {
        let some = |value: &str| Some(value.to_string());
        for (auth, firestore) in [
            (some("127.0.0.1:9099"), None),
            (None, some("127.0.0.1:8080")),
        ] {
            let error =
                FirebaseConfig::resolve(some("prod-key"), some("prod-project"), auth, firestore)
                    .expect_err("one emulator host alone must not fall through to production");
            assert!(
                error.contains("Only one Firebase emulator host is set"),
                "{error}"
            );
        }
        let emulators = FirebaseConfig::resolve(
            some("prod-key"),
            None,
            some("127.0.0.1:9099"),
            some("127.0.0.1:8080"),
        )
        .unwrap();
        assert_eq!(emulators.project_id, "demo-kechimochi");
        assert!(emulators.firestore_base_url.contains("127.0.0.1:8080"));
        let production =
            FirebaseConfig::resolve(some("prod-key"), some("prod-project"), None, None).unwrap();
        assert!(!production.firestore_base_url.contains("127.0.0.1"));
    }

    /// In-memory session store for tests across the crate.
    #[derive(Debug, Default, Clone)]
    pub(crate) struct MemoryTokenStore {
        pub session: std::sync::Arc<Mutex<Option<StoredAuthSession>>>,
    }

    impl MemoryTokenStore {
        pub(crate) fn signed_in(uid: &str, email: &str) -> Self {
            let store = Self::default();
            store
                .save_session(&StoredAuthSession {
                    uid: uid.to_string(),
                    email: email.to_string(),
                    refresh_token: "refresh".to_string(),
                    id_token: Some("id-token".to_string()),
                    id_token_expires_at: Some((Utc::now() + ChronoDuration::hours(1)).to_rfc3339()),
                    email_verified: true,
                })
                .unwrap();
            store
        }
    }

    impl SecureTokenStore for MemoryTokenStore {
        fn load_session(&self) -> Result<Option<StoredAuthSession>, String> {
            Ok(self.session.lock().unwrap().clone())
        }

        fn save_session(&self, session: &StoredAuthSession) -> Result<(), String> {
            *self.session.lock().unwrap() = Some(session.clone());
            Ok(())
        }

        fn clear_session(&self) -> Result<(), String> {
            *self.session.lock().unwrap() = None;
            Ok(())
        }
    }

    fn session_expiring_in(seconds: i64) -> StoredAuthSession {
        StoredAuthSession {
            uid: "uid".to_string(),
            email: "a@example.com".to_string(),
            refresh_token: "r".to_string(),
            id_token: Some("t".to_string()),
            id_token_expires_at: Some((Utc::now() + ChronoDuration::seconds(seconds)).to_rfc3339()),
            email_verified: false,
        }
    }

    #[test]
    fn id_token_freshness_respects_the_safety_margin() {
        assert!(id_token_is_fresh(&session_expiring_in(3600)));
        assert!(!id_token_is_fresh(&session_expiring_in(30)));
        assert!(!id_token_is_fresh(&session_expiring_in(-10)));
        let mut missing = session_expiring_in(3600);
        missing.id_token_expires_at = None;
        assert!(!id_token_is_fresh(&missing));
    }

    #[test]
    fn auth_error_codes_map_to_friendly_messages() {
        assert_eq!(
            map_auth_error_code("WEAK_PASSWORD : Password should be at least 6 characters"),
            AuthApiError::Api("Choose a stronger password.".to_string())
        );
        assert_eq!(
            map_auth_error_code("INVALID_LOGIN_CREDENTIALS"),
            AuthApiError::Api("The email address or password is incorrect.".to_string())
        );
        assert!(matches!(
            map_auth_error_code("TOKEN_EXPIRED"),
            AuthApiError::SessionRevoked(_)
        ));
        assert!(matches!(
            map_auth_error_code("USER_DISABLED"),
            AuthApiError::SessionRevoked(_)
        ));
        assert_eq!(
            map_auth_error_code("CONFIGURATION_NOT_FOUND"),
            AuthApiError::Api(
                "Email sign-in is not enabled for this Firebase project.".to_string()
            )
        );
        assert!(matches!(
            map_auth_error_code("SOMETHING_NEW"),
            AuthApiError::Api(message) if message.contains("SOMETHING_NEW")
        ));
    }

    #[test]
    fn credentials_are_validated_before_any_request() {
        assert!(validate_credentials("someone@example.com", "longenough").is_ok());
        assert!(validate_credentials("not-an-email", "longenough").is_err());
        assert!(validate_credentials("someone@example.com", "short").is_err());
    }

    #[test]
    fn emulator_config_uses_emulator_hosts() {
        let config =
            FirebaseConfig::for_emulators("demo-kechimochi", "127.0.0.1:9099", "127.0.0.1:8080");
        assert_eq!(
            config.identity_base_url,
            "http://127.0.0.1:9099/identitytoolkit.googleapis.com/v1"
        );
        assert_eq!(config.firestore_base_url, "http://127.0.0.1:8080/v1");
    }

    #[test]
    fn file_store_round_trips_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = android_token_store_path(dir.path());
        let store = FileSecureTokenStore::new(path.clone());
        assert_eq!(store.load_session().unwrap(), None);

        let session = session_expiring_in(3600);
        store.save_session(&session).unwrap();
        #[cfg(unix)]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // A fresh instance (simulating process restart) reloads the persisted session.
        let reloaded_store = FileSecureTokenStore::new(path.clone());
        assert_eq!(reloaded_store.load_session().unwrap(), Some(session));

        let mut updated = session_expiring_in(7200);
        updated.refresh_token = "rotated-refresh".to_string();
        reloaded_store.save_session(&updated).unwrap();
        assert_eq!(store.load_session().unwrap(), Some(updated));

        store.clear_session().unwrap();
        store.clear_session().unwrap();
        assert_eq!(reloaded_store.load_session().unwrap(), None);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn missing_session_asks_the_user_to_sign_in() {
        let config = FirebaseConfig::new("key", "project");
        let error = get_valid_id_token(&config, &MemoryTokenStore::default())
            .await
            .unwrap_err();
        assert!(error.contains("Sign in"));
    }

    #[tokio::test]
    async fn fresh_cached_token_is_used_without_a_request() {
        // Unroutable endpoints: any network call would fail the test.
        let mut config = FirebaseConfig::new("key", "project");
        config.token_base_url = "http://127.0.0.1:9/never".to_string();
        let store = MemoryTokenStore::signed_in("uid-1", "a@example.com");
        let (token, uid) = get_valid_id_token(&config, &store).await.unwrap();
        assert_eq!((token.as_str(), uid.as_str()), ("id-token", "uid-1"));
    }

    #[test]
    fn persisted_keyring_session_stays_under_windows_limit_and_stays_backwards_compatible() {
        let session = StoredAuthSession {
            uid: "u".repeat(28),
            email: format!("{}@example.com", "a".repeat(48)), // 60 chars total
            refresh_token: "r".repeat(300),
            id_token: Some("j".repeat(1200)),
            id_token_expires_at: Some("2026-12-20T20:00:00+00:00".to_string()),
            email_verified: true,
        };
        assert_eq!(session.email.len(), 60);

        let persisted = serialize_persisted_session(&session).unwrap();
        assert!(
            persisted.len() < 1200,
            "expected slim keyring JSON < 1200 chars, got {} chars",
            persisted.len()
        );
        assert!(!persisted.contains("id_token"));

        let loaded = deserialize_persisted_session(&persisted).unwrap();
        assert_eq!(loaded.uid, session.uid);
        assert_eq!(loaded.email, session.email);
        assert_eq!(loaded.refresh_token, session.refresh_token);
        assert_eq!(loaded.email_verified, session.email_verified);
        assert_eq!(loaded.id_token, None);
        assert_eq!(loaded.id_token_expires_at, None);

        // Saving whatever load_session returned (with id_token: None) succeeds.
        assert_eq!(serialize_persisted_session(&loaded).unwrap(), persisted);

        // Legacy keyring payloads that still contained id_token/id_token_expires_at load cleanly.
        let legacy_json = serde_json::to_string(&session).unwrap();
        assert!(legacy_json.contains("id_token"));
        assert_eq!(deserialize_persisted_session(&legacy_json).unwrap(), loaded);
    }

    #[tokio::test]
    async fn slim_session_without_cached_id_token_refreshes_on_first_use() {
        use axum::{routing::post, Json, Router};

        let app = Router::new().route(
            "/token",
            post(|| async {
                Json(json!({
                    "id_token": "fresh-id-token",
                    "refresh_token": "rotated-refresh-token",
                    "expires_in": "3600",
                    "user_id": "uid-slim"
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = FirebaseConfig::new("test-key", "demo-kechimochi");
        config.token_base_url = format!("http://{addr}");

        let store = MemoryTokenStore::default();
        store
            .save_session(&StoredAuthSession {
                uid: "uid-slim".to_string(),
                email: "slim@example.com".to_string(),
                refresh_token: "initial-refresh-token".to_string(),
                id_token: None,
                id_token_expires_at: None,
                email_verified: true,
            })
            .unwrap();

        let (token, uid) = get_valid_id_token(&config, &store).await.unwrap();
        assert_eq!(token, "fresh-id-token");
        assert_eq!(uid, "uid-slim");

        let saved = store.load_session().unwrap().unwrap();
        assert_eq!(saved.id_token.as_deref(), Some("fresh-id-token"));
        assert_eq!(saved.refresh_token, "rotated-refresh-token");
        assert!(id_token_is_fresh(&saved));

        server.abort();
    }
}
