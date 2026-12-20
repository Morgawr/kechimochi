pub mod app_file_io;
pub mod backup;
pub mod csv_import;
pub mod dashboard_data;
pub mod database_recovery;
pub mod db;
pub mod http_api;
pub mod instance_lock;
pub mod library_data;
pub mod models;
pub mod profile_picture;
pub mod read_performance;
pub mod remote_fetch;
pub mod sync_auth;
pub mod sync_cover_blobs;
pub mod sync_firebase;
pub mod sync_merge;
pub mod sync_orchestrator;
pub mod sync_remote;
pub mod sync_snapshot;
pub mod sync_state;
pub mod timeline_data;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::fs;
use std::future::Future;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{Emitter, Manager, State};

use models::{
    ActivityLog, ActivitySummary, DailyHeatmap, DashboardHeatmapYearRequest,
    DashboardHeatmapYearResponse, DashboardRangeRequest, DashboardRangeResponse,
    DashboardRecentLogsRequest, DashboardRecentPage, DashboardSnapshot, DashboardSnapshotRequest,
    LibrarySnapshot, LibrarySnapshotRequest, Media, Milestone, ProfilePicture, TimelineBucketPage,
    TimelineBucketRequest, TimelineEvent, TimelinePage, TimelinePageRequest,
};

// Database state
pub struct DbState {
    pub conn: Arc<Mutex<Connection>>,
}

#[derive(Debug, Clone)]
pub enum StartupMode {
    Ready,
    RecoveryRequired(database_recovery::DatabaseRecoverySession),
    Blocked(String),
}

pub struct StartupState {
    pub mode: Mutex<StartupMode>,
}

const SYNC_COMMAND_TIMEOUT_SECS: u64 = 120;
const CREATE_SYNC_PROFILE_TIMEOUT_SECS: u64 = 900;
const RECOVERY_SYNC_TIMEOUT_SECS: u64 = 900;
const SYNC_PROGRESS_EVENT: &str = "sync-progress";
const LOCAL_COVER_SOURCE_BYTES: usize = 32 * 1024 * 1024;
const SKIP_LEGACY_LOCAL_PROFILE_MIGRATION_ENV: &str =
    "KECHIMOCHI_E2E_SKIP_LEGACY_LOCAL_PROFILE_MIGRATION";
const DISABLE_WINDOW_MANAGEMENT_ENV: &str = "KECHIMOCHI_DISABLE_WINDOW_MANAGEMENT";

#[cfg(desktop)]
fn window_management_enabled() -> bool {
    std::env::var(DISABLE_WINDOW_MANAGEMENT_ENV).is_err()
}

/// Clamps a window's outer size so it fits within the monitor work area minus a
/// margin. Only ever shrinks the window — a window that already fits is returned
/// unchanged — and each dimension is clamped independently. Returns the
/// `(width, height)` to apply.
#[cfg(desktop)]
fn clamp_size_to_work_area(
    outer_width: u32,
    outer_height: u32,
    work_width: u32,
    work_height: u32,
    margin: u32,
) -> (u32, u32) {
    let max_width = work_width.saturating_sub(margin);
    let max_height = work_height.saturating_sub(margin);
    (outer_width.min(max_width), outer_height.min(max_height))
}

type SyncTokenStore = Box<dyn sync_auth::SecureTokenStore>;
type SyncDbConn = Arc<Mutex<Connection>>;

const LOCAL_HTTP_API_CONFIG_FILE: &str = "local_http_api.json";
const LOCAL_HTTP_API_CONFIG_MAX_BYTES: usize = 64 * 1024;
const DEFAULT_LOCAL_HTTP_API_PORT: u16 = 3031;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalHttpApiConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_local_http_api_bind_host")]
    pub bind_host: String,
    #[serde(default = "default_local_http_api_port")]
    pub port: u16,
    #[serde(default = "default_local_http_api_scope")]
    pub scope: http_api::HttpApiScope,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
}

impl Default for LocalHttpApiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_host: default_local_http_api_bind_host(),
            port: DEFAULT_LOCAL_HTTP_API_PORT,
            scope: http_api::HttpApiScope::Automation,
            allowed_origins: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalHttpApiStatus {
    pub supported: bool,
    pub enabled: bool,
    pub running: bool,
    pub bind_host: String,
    pub port: u16,
    pub scope: http_api::HttpApiScope,
    pub allowed_origins: Vec<String>,
    pub url: Option<String>,
    pub last_error: Option<String>,
}

struct LocalHttpApiServer {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    bound_addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

struct LocalHttpApiRuntime {
    config: LocalHttpApiConfig,
    server: Option<LocalHttpApiServer>,
    last_error: Option<String>,
    revision: u64,
}

#[derive(Clone)]
pub struct LocalHttpApiState {
    inner: Arc<Mutex<LocalHttpApiRuntime>>,
    transition: Arc<tokio::sync::Mutex<()>>,
}

impl LocalHttpApiState {
    fn new(config: LocalHttpApiConfig) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LocalHttpApiRuntime {
                config,
                server: None,
                last_error: None,
                revision: 0,
            })),
            transition: Arc::new(tokio::sync::Mutex::new(())),
        }
    }
}

fn with_conn<T, F>(state: &State<DbState>, operation: F) -> Result<T, String>
where
    F: FnOnce(&Connection) -> Result<T, String>,
{
    let conn = state.conn.lock().map_err(|error| error.to_string())?;
    operation(&conn)
}

/// Dashboard reads can scan several years of aggregates. Run them on Tauri's
/// blocking pool so SQLite work cannot stall the desktop event loop. The same
/// connection mutex remains held for the complete read transaction, including
/// all attached profile databases.
async fn run_measured_read<T, F>(
    conn: Arc<Mutex<Connection>>,
    operation: &'static str,
    query: F,
) -> Result<T, String>
where
    T: Serialize + Send + 'static,
    F: FnOnce(&Connection) -> rusqlite::Result<read_performance::Measured<T>> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || {
        let conn = conn
            .lock()
            .map_err(|_| "Database lock was poisoned".to_string())?;
        let measured = query(&conn).map_err(|error| error.to_string())?;
        read_performance::log_measured_response(operation, &measured);
        Ok(measured.value)
    })
    .await
    .map_err(|error| format!("Read query task failed: {error}"))?
}

fn mark_sync_dirty(app_handle: &tauri::AppHandle) -> Result<(), String> {
    let app_dir = db::get_data_dir(app_handle);
    sync_state::mark_sync_dirty_if_configured(&app_dir)?;
    Ok(())
}

fn run_dirty_command<T, F>(
    app_handle: &tauri::AppHandle,
    state: &State<'_, DbState>,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce(&mut Connection) -> Result<T, String>,
{
    // Sync finalization holds this same database mutex while comparing the live
    // snapshot and writing Clean. Marking Dirty while holding it means a writer
    // cannot mark early, wait behind finalization, and then commit after
    // finalization has overwritten that marker.
    let mut conn = state.conn.lock().map_err(|error| error.to_string())?;
    mark_sync_dirty(app_handle)?;
    operation(&mut conn)
}

fn firebase_config() -> Result<sync_auth::FirebaseConfig, String> {
    sync_auth::FirebaseConfig::from_env()
}

fn sync_token_store(app_dir: &std::path::Path) -> Box<dyn sync_auth::SecureTokenStore> {
    sync_auth::default_secure_token_store(app_dir)
}

fn default_local_http_api_bind_host() -> String {
    "127.0.0.1".to_string()
}

fn default_local_http_api_port() -> u16 {
    DEFAULT_LOCAL_HTTP_API_PORT
}

fn default_local_http_api_scope() -> http_api::HttpApiScope {
    http_api::HttpApiScope::Automation
}

#[cfg(mobile)]
fn local_http_api_supported() -> bool {
    false
}

#[cfg(desktop)]
fn local_http_api_supported() -> bool {
    true
}

fn local_http_api_config_path(app_handle: &tauri::AppHandle) -> std::path::PathBuf {
    db::get_data_dir(app_handle).join(LOCAL_HTTP_API_CONFIG_FILE)
}

fn load_local_http_api_config(app_handle: &tauri::AppHandle) -> LocalHttpApiConfig {
    let path = local_http_api_config_path(app_handle);
    let Ok(mut file) = fs::File::open(&path) else {
        return LocalHttpApiConfig::default();
    };
    if file
        .metadata()
        .map(|metadata| metadata.len() > LOCAL_HTTP_API_CONFIG_MAX_BYTES as u64)
        .unwrap_or(true)
    {
        return LocalHttpApiConfig::default();
    }
    let mut bytes = Vec::new();
    if (&mut file)
        .take(LOCAL_HTTP_API_CONFIG_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() > LOCAL_HTTP_API_CONFIG_MAX_BYTES
    {
        return LocalHttpApiConfig::default();
    }
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_local_http_api_config(
    app_handle: &tauri::AppHandle,
    config: &LocalHttpApiConfig,
) -> Result<(), String> {
    let path = local_http_api_config_path(app_handle);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(config).map_err(|e| e.to_string())?;
    if bytes.len() > LOCAL_HTTP_API_CONFIG_MAX_BYTES {
        return Err(format!(
            "Local HTTP API configuration exceeds the {} byte limit.",
            LOCAL_HTTP_API_CONFIG_MAX_BYTES
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| "Local HTTP API config path has no parent directory.".to_string())?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    staged.write_all(&bytes).map_err(|e| e.to_string())?;
    staged.as_file_mut().sync_all().map_err(|e| e.to_string())?;
    staged.persist(&path).map_err(|e| e.error.to_string())?;
    if let Ok(directory) = fs::File::open(parent) {
        let _ = directory.sync_all();
    }
    Ok(())
}

fn normalize_local_http_api_config(
    mut config: LocalHttpApiConfig,
) -> Result<LocalHttpApiConfig, String> {
    config.bind_host = config.bind_host.trim().to_string();
    if config.bind_host != "127.0.0.1" && config.bind_host != "0.0.0.0" {
        return Err("Local HTTP API bind host must be 127.0.0.1 or 0.0.0.0.".to_string());
    }
    if config.port == 0 {
        return Err("Local HTTP API port must be between 1 and 65535.".to_string());
    }

    let mut origins = Vec::new();
    for origin in config.allowed_origins {
        let origin = origin.trim();
        if origin.is_empty() {
            continue;
        }
        origins.push(normalize_cors_origin(origin)?);
    }
    origins.sort();
    origins.dedup();
    config.allowed_origins = origins;
    Ok(config)
}

fn normalize_cors_origin(origin: &str) -> Result<String, String> {
    let parsed = url::Url::parse(origin)
        .map_err(|_| format!("Invalid CORS origin: {origin}. Use an exact http(s) origin."))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!(
            "Invalid CORS origin: {origin}. Only http and https origins are supported."
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() || parsed.path() != "/" {
        return Err(format!(
            "Invalid CORS origin: {origin}. Use only scheme, host, and optional port."
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "Invalid CORS origin: {origin}. Origins cannot contain credentials."
        ));
    }
    if parsed.host_str().is_none() {
        return Err(format!("Invalid CORS origin: {origin}. Missing host."));
    }
    Ok(parsed.origin().ascii_serialization())
}

fn local_http_api_status_from_runtime(runtime: &LocalHttpApiRuntime) -> LocalHttpApiStatus {
    let running = runtime.server.is_some();
    let url = runtime
        .server
        .as_ref()
        .map(|server| local_http_api_url(&runtime.config, server.bound_addr));
    LocalHttpApiStatus {
        supported: local_http_api_supported(),
        enabled: runtime.config.enabled,
        running,
        bind_host: runtime.config.bind_host.clone(),
        port: runtime.config.port,
        scope: runtime.config.scope,
        allowed_origins: runtime.config.allowed_origins.clone(),
        url,
        last_error: runtime.last_error.clone(),
    }
}

fn local_http_api_url(config: &LocalHttpApiConfig, bound_addr: SocketAddr) -> String {
    let host = if config.bind_host == "0.0.0.0" {
        "127.0.0.1".to_string()
    } else {
        config.bind_host.clone()
    };
    format!("http://{}:{}", host, bound_addr.port())
}

async fn stop_local_http_api_server(mut server: LocalHttpApiServer) {
    if let Some(shutdown) = server.shutdown.take() {
        let _ = shutdown.send(());
    }

    let timeout = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(timeout);

    tokio::select! {
        _ = &mut server.task => {}
        _ = &mut timeout => {
            server.task.abort();
            let _ = server.task.await;
        }
    }
}

async fn start_local_http_api_server(
    app_handle: tauri::AppHandle,
    conn: Arc<Mutex<Connection>>,
    config: &LocalHttpApiConfig,
) -> Result<LocalHttpApiServer, String> {
    if !local_http_api_supported() {
        return Err("Local HTTP API is not supported on this platform.".to_string());
    }

    let addr = format!("{}:{}", config.bind_host, config.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("Failed to bind local HTTP API on {addr}: {e}"))?;
    let bound_addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    let dirty_app_handle = app_handle.clone();
    let mark_dirty: http_api::DirtyCallback = Arc::new(move || mark_sync_dirty(&dirty_app_handle));
    let api_state = Arc::new(http_api::HttpApiState::new(
        conn,
        db::get_data_dir(&app_handle),
        Some(mark_dirty),
    ));
    let host_policy = if config.bind_host == "0.0.0.0" {
        http_api::HostValidationPolicy::LocalNetwork
    } else {
        http_api::HostValidationPolicy::LocalOnly
    };
    let router = http_api::build_api_router(
        api_state,
        http_api::HttpApiRouterConfig {
            scope: config.scope,
            cors: http_api::HttpApiCors::AllowedOrigins(config.allowed_origins.clone()),
            host_policy,
        },
    );

    let task = tokio::spawn(async move {
        let result = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        })
        .await;
        if let Err(error) = result {
            eprintln!("[kechimochi] local HTTP API stopped with error: {error}");
        }
    });

    Ok(LocalHttpApiServer {
        shutdown: Some(shutdown_tx),
        bound_addr,
        task,
    })
}

async fn apply_local_http_api_config(
    app_handle: tauri::AppHandle,
    conn: Arc<Mutex<Connection>>,
    api_state: &LocalHttpApiState,
    config: LocalHttpApiConfig,
    persist: bool,
) -> Result<LocalHttpApiStatus, String> {
    let _transition = api_state.transition.lock().await;
    let requested_config = normalize_local_http_api_config(config)?;
    let (old_server, old_config) = {
        let mut runtime = api_state.inner.lock().unwrap();
        runtime.revision = runtime.revision.saturating_add(1);
        (runtime.server.take(), runtime.config.clone())
    };
    if let Some(server) = old_server {
        stop_local_http_api_server(server).await;
    }

    let mut actual_config = requested_config.clone();
    let mut last_error = None;
    let mut server = if requested_config.enabled {
        match start_local_http_api_server(app_handle.clone(), conn.clone(), &requested_config).await
        {
            Ok(server) => Some(server),
            Err(error) => {
                actual_config.enabled = false;
                last_error = Some(error);
                None
            }
        }
    } else {
        None
    };

    if persist {
        if let Err(persist_error) = write_local_http_api_config(&app_handle, &actual_config) {
            if let Some(started_server) = server.take() {
                stop_local_http_api_server(started_server).await;
            }
            let (restored_server, restore_error) = if old_config.enabled {
                match start_local_http_api_server(app_handle.clone(), conn, &old_config).await {
                    Ok(server) => (Some(server), None),
                    Err(error) => (None, Some(error)),
                }
            } else {
                (None, None)
            };
            let error = if let Some(restore_error) = restore_error {
                format!(
                    "Failed to save local HTTP API settings: {persist_error}; the previous listener also could not be restored: {restore_error}"
                )
            } else {
                format!("Failed to save local HTTP API settings: {persist_error}")
            };
            let mut runtime = api_state.inner.lock().unwrap();
            runtime.config = old_config;
            runtime.server = restored_server;
            runtime.last_error = Some(error.clone());
            return Err(error);
        }
    }

    let mut runtime = api_state.inner.lock().unwrap();
    runtime.config = actual_config;
    runtime.server = server;
    runtime.last_error = last_error;
    Ok(local_http_api_status_from_runtime(&runtime))
}

fn sync_command_setup(
    app_handle: &tauri::AppHandle,
) -> Result<
    (
        std::path::PathBuf,
        sync_auth::FirebaseConfig,
        SyncTokenStore,
    ),
    String,
> {
    let app_dir = db::get_data_dir(app_handle);
    let token_store = sync_token_store(&app_dir);
    ensure_session_matches_linked_account(&app_dir, token_store.as_ref())?;
    Ok((app_dir, firebase_config()?, token_store))
}

/// A device's cloud profile belongs to the account that linked it. Refuse to
/// sync it with a different signed-in account instead of mixing two users'
/// data; signing out clears the link.
fn ensure_session_matches_linked_account(
    app_dir: &std::path::Path,
    token_store: &dyn sync_auth::SecureTokenStore,
) -> Result<(), String> {
    let Some(config) = sync_state::load_sync_config(app_dir)? else {
        return Ok(());
    };
    let Some(linked_uid) = config.account_uid else {
        // Written by a pre-Firebase (Google Drive) build: that profile does not
        // exist in this account's cloud, so syncing against it can only fail.
        return Err(
            "This device is still linked to a cloud profile from an older version of the app. Sign out (or disconnect sync) on this device, then enable sync again."
                .to_string(),
        );
    };
    match sync_auth::load_account_uid(token_store)? {
        Some(uid) if uid == linked_uid => Ok(()),
        Some(_) => Err(
            "This device's cloud profile belongs to a different AichiMochi account. Sign out and sign in with that account, or disconnect sync first."
                .to_string(),
        ),
        None => Err("Sign in to your AichiMochi account to use cloud sync.".to_string()),
    }
}

fn sync_progress_reporter(
    app_handle: tauri::AppHandle,
    activity_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
) -> impl Fn(sync_orchestrator::SyncProgressUpdate) + Send + Sync + 'static {
    move |update| {
        if let Some(activity_tx) = activity_tx.as_ref() {
            let _ = activity_tx.send(());
        }
        let _ = app_handle.emit(SYNC_PROGRESS_EVENT, update);
    }
}

async fn with_sync_command_timeout<T, F>(
    operation_name: &str,
    timeout_secs: u64,
    mut activity_rx: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
    operation: F,
) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    if activity_rx.is_none() {
        return match tokio::time::timeout(Duration::from_secs(timeout_secs), operation).await {
            Ok(result) => result,
            Err(_) => Err(format!("{operation_name} timed out. Please try again.")),
        };
    }

    let timeout = Duration::from_secs(timeout_secs);
    tokio::pin!(operation);
    let sleep = tokio::time::sleep(timeout);
    tokio::pin!(sleep);

    loop {
        tokio::select! {
            result = &mut operation => return result,
            maybe_activity = async {
                match activity_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<()>>().await,
                }
            } => {
                match maybe_activity {
                    Some(_) => sleep.as_mut().reset(tokio::time::Instant::now() + timeout),
                    None => activity_rx = None,
                }
            },
            _ = &mut sleep => {
                return Err(format!(
                    "{operation_name} timed out while waiting for sync progress. Please try again."
                ));
            }
        }
    }
}

async fn with_sync_command<T, F, Fut>(
    app_handle: &tauri::AppHandle,
    operation_name: &str,
    timeout_secs: u64,
    activity_rx: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce(std::path::PathBuf, sync_auth::FirebaseConfig, SyncTokenStore) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let (app_dir, config, token_store) = sync_command_setup(app_handle)?;
    with_sync_command_timeout(
        operation_name,
        timeout_secs,
        activity_rx,
        operation(app_dir, config, token_store),
    )
    .await
}

async fn with_sync_db_command<T, F, Fut>(
    app_handle: &tauri::AppHandle,
    state: &State<'_, DbState>,
    operation_name: &str,
    timeout_secs: u64,
    activity_rx: Option<tokio::sync::mpsc::UnboundedReceiver<()>>,
    operation: F,
) -> Result<T, String>
where
    F: FnOnce(std::path::PathBuf, SyncDbConn, sync_auth::FirebaseConfig, SyncTokenStore) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let conn = state.conn.clone();
    with_sync_command(
        app_handle,
        operation_name,
        timeout_secs,
        activity_rx,
        move |app_dir, config, token_store| operation(app_dir, conn, config, token_store),
    )
    .await
}

#[tauri::command]
fn get_all_media(state: State<DbState>) -> Result<Vec<Media>, String> {
    with_conn(&state, |conn| {
        db::get_all_media(conn).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn add_media(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    media: Media,
) -> Result<i64, String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::add_media_with_id(conn, &media).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn update_media(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    media: Media,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::update_media(conn, &media).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn delete_media(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    id: i64,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::delete_media(conn, id).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn add_log(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    log: ActivityLog,
) -> Result<i64, String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::add_log(conn, &log).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn delete_log(app_handle: tauri::AppHandle, state: State<DbState>, id: i64) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::delete_log(conn, id).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn update_log(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    log: ActivityLog,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::update_log(conn, &log).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn get_logs(state: State<DbState>) -> Result<Vec<ActivitySummary>, String> {
    with_conn(&state, |conn| db::get_logs(conn).map_err(|e| e.to_string()))
}

#[tauri::command]
fn get_heatmap(state: State<DbState>) -> Result<Vec<DailyHeatmap>, String> {
    with_conn(&state, |conn| {
        db::get_heatmap(conn).map_err(|e| e.to_string())
    })
}

#[tauri::command]
async fn get_dashboard_snapshot(
    state: State<'_, DbState>,
    request: DashboardSnapshotRequest,
) -> Result<DashboardSnapshot, String> {
    dashboard_data::validate_snapshot_request(&request)?;
    let conn = state.conn.clone();
    run_measured_read(conn, "dashboard_snapshot", move |conn| {
        dashboard_data::get_dashboard_snapshot(conn, &request)
    })
    .await
}

#[tauri::command]
async fn get_dashboard_range(
    state: State<'_, DbState>,
    request: DashboardRangeRequest,
) -> Result<DashboardRangeResponse, String> {
    dashboard_data::validate_range_request(&request)?;
    let conn = state.conn.clone();
    run_measured_read(conn, "dashboard_range", move |conn| {
        dashboard_data::get_dashboard_range(conn, &request)
    })
    .await
}

#[tauri::command]
async fn get_dashboard_heatmap_year(
    state: State<'_, DbState>,
    request: DashboardHeatmapYearRequest,
) -> Result<DashboardHeatmapYearResponse, String> {
    dashboard_data::validate_heatmap_request(&request)?;
    let conn = state.conn.clone();
    run_measured_read(conn, "dashboard_heatmap_year", move |conn| {
        dashboard_data::get_dashboard_heatmap_year(conn, &request)
    })
    .await
}

#[tauri::command]
async fn get_dashboard_recent_logs(
    state: State<'_, DbState>,
    request: DashboardRecentLogsRequest,
) -> Result<DashboardRecentPage, String> {
    dashboard_data::validate_recent_request(&request)?;
    let conn = state.conn.clone();
    run_measured_read(conn, "dashboard_recent_logs", move |conn| {
        dashboard_data::get_dashboard_recent_logs(conn, &request)
    })
    .await
}

#[tauri::command]
async fn get_library_snapshot(
    state: State<'_, DbState>,
    request: LibrarySnapshotRequest,
) -> Result<LibrarySnapshot, String> {
    let conn = state.conn.clone();
    run_measured_read(conn, "library_snapshot", move |conn| {
        library_data::get_library_snapshot(conn, &request)
    })
    .await
}

#[tauri::command]
fn get_logs_for_media(
    state: State<DbState>,
    media_id: i64,
) -> Result<Vec<ActivitySummary>, String> {
    with_conn(&state, |conn| {
        db::get_logs_for_media(conn, media_id).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn get_timeline_events(state: State<DbState>) -> Result<Vec<TimelineEvent>, String> {
    with_conn(&state, |conn| {
        db::get_timeline_events(conn).map_err(|e| e.to_string())
    })
}

#[tauri::command]
async fn get_timeline_page(
    state: State<'_, DbState>,
    request: TimelinePageRequest,
) -> Result<TimelinePage, String> {
    timeline_data::validate_page_request(&request)?;
    let conn = state.conn.clone();
    run_measured_read(conn, "timeline_page", move |conn| {
        timeline_data::get_timeline_page(conn, &request)
    })
    .await
}

#[tauri::command]
async fn get_timeline_buckets(
    state: State<'_, DbState>,
    request: TimelineBucketRequest,
) -> Result<TimelineBucketPage, String> {
    timeline_data::validate_bucket_request(&request)?;
    let conn = state.conn.clone();
    run_measured_read(conn, "timeline_buckets", move |conn| {
        timeline_data::get_timeline_buckets(conn, &request)
    })
    .await
}

#[tauri::command]
fn get_milestones(state: State<DbState>, media_uid: String) -> Result<Vec<Milestone>, String> {
    with_conn(&state, |conn| {
        db::get_milestones_for_media_uid(conn, &media_uid).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn add_milestone(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    milestone: Milestone,
) -> Result<i64, String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::add_milestone(conn, &milestone).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn delete_milestone(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    id: i64,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::delete_milestone(conn, id).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn delete_milestones_for_media(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    media_uid: String,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::delete_milestones_for_media_uid(conn, &media_uid).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn update_milestone(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    milestone: Milestone,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::update_milestone(conn, &milestone).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn export_milestones_csv(state: State<DbState>, file_path: String) -> Result<usize, String> {
    with_conn(&state, |conn| {
        csv_import::export_milestones_csv(conn, &file_path)
    })
}

#[tauri::command]
fn import_milestones_csv(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    file_path: String,
) -> Result<usize, String> {
    let file = app_file_io::open_input_file(&app_handle, &file_path)?;
    run_dirty_command(&app_handle, &state, |conn| {
        csv_import::import_milestones_csv_from_reader(conn, file)
    })
}

#[tauri::command]
fn upload_cover_image(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    media_id: i64,
    path: String,
) -> Result<String, String> {
    let covers_dir = db::get_data_dir(&app_handle).join("covers");
    let bytes =
        app_file_io::read_input_bytes_with_limit(&app_handle, &path, LOCAL_COVER_SOURCE_BYTES)?;
    let extension = remote_fetch::infer_image_extension(&bytes)?;
    run_dirty_command(&app_handle, &state, |conn| {
        db::save_cover_bytes(conn, covers_dir, media_id, bytes, &extension)
    })
}

#[tauri::command]
fn read_file_bytes(
    app_handle: tauri::AppHandle,
    path: String,
) -> Result<tauri::ipc::Response, String> {
    app_file_io::read_input_bytes(&app_handle, &path).map(tauri::ipc::Response::new)
}

#[tauri::command]
fn save_binary_file(file_path: String, bytes: Vec<u8>) -> Result<(), String> {
    app_file_io::write_output_bytes_atomic(&file_path, &bytes)
}

#[tauri::command]
async fn fetch_remote_bytes(url: String) -> Result<Vec<u8>, String> {
    remote_fetch::fetch_public(remote_fetch::PublicFetchRequest {
        url,
        method: reqwest::Method::GET,
        body: None,
        headers: std::collections::HashMap::new(),
        max_response_bytes: remote_fetch::MAX_BINARY_RESPONSE_BYTES,
    })
    .await
    .map(|response| response.bytes)
}

#[tauri::command]
async fn fetch_external_json(
    url: String,
    method: String,
    body: Option<String>,
    headers: Option<std::collections::HashMap<String, String>>,
) -> Result<String, String> {
    let method = match method.to_uppercase().as_str() {
        "POST" => reqwest::Method::POST,
        "GET" => reqwest::Method::GET,
        _ => return Err("Only GET and POST remote requests are supported".to_string()),
    };
    let mut headers = headers.unwrap_or_default();
    if body.is_some()
        && !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("content-type"))
    {
        headers.insert("Content-Type".to_string(), "application/json".to_string());
    }
    let response = remote_fetch::fetch_public(remote_fetch::PublicFetchRequest {
        url,
        method,
        body: body.map(String::into_bytes),
        headers,
        max_response_bytes: remote_fetch::MAX_TEXT_RESPONSE_BYTES,
    })
    .await?;
    Ok(String::from_utf8_lossy(&response.bytes).into_owned())
}

#[tauri::command]
async fn download_and_save_image(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
    media_id: i64,
    url: String,
) -> Result<String, String> {
    let bytes_vec = remote_fetch::fetch_public(remote_fetch::PublicFetchRequest {
        url,
        method: reqwest::Method::GET,
        body: None,
        headers: std::collections::HashMap::new(),
        max_response_bytes: remote_fetch::MAX_BINARY_RESPONSE_BYTES,
    })
    .await?
    .bytes;
    let extension = remote_fetch::infer_image_extension(&bytes_vec)?;

    let covers_dir = db::get_data_dir(&app_handle).join("covers");

    run_dirty_command(&app_handle, &state, |conn| {
        db::save_cover_bytes(conn, covers_dir, media_id, bytes_vec, &extension)
    })
}

#[tauri::command]
fn import_csv(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    file_path: String,
) -> Result<usize, String> {
    let file = app_file_io::open_input_file(&app_handle, &file_path)?;
    run_dirty_command(&app_handle, &state, |conn| {
        csv_import::import_csv_from_reader(conn, file)
    })
}

#[tauri::command]
fn analyze_activity_csv(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    file_path: String,
) -> Result<csv_import::ActivityCsvAnalysis, String> {
    let file = app_file_io::open_input_file(&app_handle, &file_path)?;
    with_conn(&state, |conn| {
        csv_import::analyze_activity_csv_from_reader(conn, file)
    })
}

#[tauri::command]
fn apply_activity_import(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    request: csv_import::ActivityCsvImportRequest,
) -> Result<csv_import::ActivityCsvImportResult, String> {
    run_dirty_command(&app_handle, &state, |conn| {
        csv_import::apply_activity_import(conn, request)
    })
}

#[tauri::command]
fn export_csv(
    state: State<DbState>,
    file_path: String,
    start_date: Option<String>,
    end_date: Option<String>,
) -> Result<usize, String> {
    with_conn(&state, |conn| {
        csv_import::export_logs_csv(conn, &file_path, start_date, end_date)
    })
}

#[tauri::command]
fn export_media_csv(state: State<DbState>, file_path: String) -> Result<usize, String> {
    with_conn(&state, |conn| {
        csv_import::export_media_csv(conn, &file_path)
    })
}

#[tauri::command]
fn analyze_media_csv(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    file_path: String,
) -> Result<Vec<csv_import::MediaConflict>, String> {
    let file = app_file_io::open_input_file(&app_handle, &file_path)?;
    with_conn(&state, |conn| {
        csv_import::analyze_media_csv_from_reader(conn, file)
    })
}

#[tauri::command]
fn apply_media_import(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    records: Vec<csv_import::MediaCsvImportSelection>,
) -> Result<usize, String> {
    let covers_dir = db::get_data_dir(&app_handle).join("covers");
    run_dirty_command(&app_handle, &state, |conn| {
        csv_import::apply_media_import(covers_dir, conn, records)
    })
}

#[tauri::command]
fn initialize_user_db(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    fallback_username: Option<String>,
) -> Result<(), String> {
    let app_dir = db::get_data_dir(&app_handle);
    let new_conn = db::init_db(app_dir, fallback_username.as_deref()).map_err(|e| e.to_string())?;
    *state.conn.lock().unwrap() = new_conn;
    Ok(())
}

#[tauri::command]
fn clear_activities(app_handle: tauri::AppHandle, state: State<DbState>) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::clear_activities(conn).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn wipe_everything(app_handle: tauri::AppHandle, state: State<DbState>) -> Result<(), String> {
    let app_dir = db::get_data_dir(&app_handle);
    let _sync_guard = sync_state::acquire_sync_lock(&app_dir)?;
    let mut conn_guard = state.conn.lock().map_err(|e| e.to_string())?;
    *conn_guard = rusqlite::Connection::open_in_memory().map_err(|e| e.to_string())?;
    let reset_result = sync_state::wipe_local_data(&app_dir);
    if let Err(error) = reset_result {
        if let Ok(connection) = db::init_db(app_dir, None) {
            *conn_guard = connection;
        }
        return Err(error);
    }
    *conn_guard = db::init_db(app_dir, None).map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
fn set_setting(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    key: String,
    value: String,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::set_setting(conn, &key, &value).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn get_setting(state: State<DbState>, key: String) -> Result<Option<String>, String> {
    with_conn(&state, |conn| {
        db::get_setting(conn, &key).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn get_username() -> String {
    get_username_logic()
}

#[tauri::command]
fn should_skip_legacy_local_profile_migration() -> bool {
    matches!(
        std::env::var(SKIP_LEGACY_LOCAL_PROFILE_MIGRATION_ENV)
            .ok()
            .as_deref(),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

#[tauri::command]
fn get_profile_picture(state: State<DbState>) -> Result<Option<ProfilePicture>, String> {
    with_conn(&state, |conn| {
        db::get_profile_picture(conn).map_err(|e| e.to_string())
    })
}

#[tauri::command]
fn upload_profile_picture(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
    path: String,
) -> Result<ProfilePicture, String> {
    let bytes = app_file_io::read_input_bytes_with_limit(
        &app_handle,
        &path,
        profile_picture::MAX_PROFILE_PICTURE_SOURCE_BYTES,
    )?;
    let profile_picture = profile_picture::process_profile_picture_bytes(&bytes)?;
    run_dirty_command(&app_handle, &state, |conn| {
        db::upsert_profile_picture(conn, &profile_picture).map_err(|e| e.to_string())?;
        Ok(profile_picture.clone())
    })
}

#[tauri::command]
fn delete_profile_picture(
    app_handle: tauri::AppHandle,
    state: State<DbState>,
) -> Result<(), String> {
    run_dirty_command(&app_handle, &state, |conn| {
        db::delete_profile_picture(conn).map_err(|e| e.to_string())
    })
}
#[tauri::command]
fn get_sync_status(app_handle: tauri::AppHandle) -> Result<sync_state::SyncStatus, String> {
    let app_dir = db::get_data_dir(&app_handle);
    let token_store = sync_token_store(&app_dir);
    let session = match token_store.load_session() {
        Ok(session) => session,
        Err(err) => {
            if sync_state::load_sync_config(&app_dir)?.is_some() {
                return Err(err);
            }
            None
        }
    };
    let authenticated = session.is_some();
    let account_email = session.map(|session| session.email);
    sync_state::get_sync_status(&app_dir, authenticated, account_email)
}

#[tauri::command]
fn clear_sync_backups(app_handle: tauri::AppHandle) -> Result<(), String> {
    let app_dir = db::get_data_dir(&app_handle);
    let _sync_guard = sync_state::acquire_sync_lock(&app_dir)?;
    sync_state::clear_sync_backups(&app_dir)
}

#[tauri::command]
fn auth_get_session(
    app_handle: tauri::AppHandle,
) -> Result<Option<sync_auth::AuthSession>, String> {
    let app_dir = db::get_data_dir(&app_handle);
    sync_auth::build_auth_session(&app_dir, sync_token_store(&app_dir).as_ref())
}

#[tauri::command]
async fn auth_sign_up(
    app_handle: tauri::AppHandle,
    email: String,
    password: String,
) -> Result<sync_auth::AuthSession, String> {
    let app_dir = db::get_data_dir(&app_handle);
    let token_store = sync_token_store(&app_dir);
    ensure_device_not_linked_to_an_account(&app_dir)?;
    sync_auth::sign_up(&firebase_config()?, token_store.as_ref(), &email, &password).await?;
    sync_auth::build_auth_session(&app_dir, token_store.as_ref())?
        .ok_or_else(|| "Sign-up did not produce a session.".to_string())
}

#[tauri::command]
async fn auth_sign_in(
    app_handle: tauri::AppHandle,
    email: String,
    password: String,
) -> Result<sync_auth::AuthSession, String> {
    let app_dir = db::get_data_dir(&app_handle);
    let token_store = sync_token_store(&app_dir);
    let previous_session = token_store.load_session()?;
    let session =
        sync_auth::sign_in(&firebase_config()?, token_store.as_ref(), &email, &password).await?;
    if let Some(config) = sync_state::load_sync_config(&app_dir)? {
        // A link without a uid (pre-Firebase build) never matches either.
        if config.account_uid.as_deref() != Some(session.uid.as_str()) {
            // Refuse the other account without touching this device's link,
            // base snapshot or pending conflicts.
            match previous_session {
                Some(previous) => token_store.save_session(&previous)?,
                None => token_store.clear_session()?,
            }
            return Err(
                "This device's cloud profile belongs to a different AichiMochi account. Disconnect sync on this device before signing in with another account."
                    .to_string(),
            );
        }
    }
    sync_auth::build_auth_session(&app_dir, token_store.as_ref())?
        .ok_or_else(|| "Sign-in did not produce a session.".to_string())
}

/// Creating a new account while this device is linked to another account's
/// profile would orphan that link; ask the user to disconnect first.
fn ensure_device_not_linked_to_an_account(app_dir: &std::path::Path) -> Result<(), String> {
    // Any link counts, including one from a pre-Firebase build without a uid.
    if sync_state::load_sync_config(app_dir)?.is_some() {
        return Err(
            "This device is linked to a cloud profile. Disconnect sync on this device before creating a new account."
                .to_string(),
        );
    }
    Ok(())
}

#[tauri::command]
async fn auth_send_password_reset(email: String) -> Result<(), String> {
    sync_auth::send_password_reset(&firebase_config()?, &email).await
}

#[tauri::command]
async fn list_remote_sync_profiles(
    app_handle: tauri::AppHandle,
) -> Result<Vec<sync_orchestrator::RemoteSyncProfileSummary>, String> {
    with_sync_command(
        &app_handle,
        "Loading cloud profiles",
        SYNC_COMMAND_TIMEOUT_SECS,
        None,
        |_, config, token_store| async move {
            sync_orchestrator::list_remote_sync_profiles(&config, token_store.as_ref()).await
        },
    )
    .await
}

#[tauri::command]
async fn create_remote_sync_profile(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
) -> Result<sync_orchestrator::SyncActionResult, String> {
    let (activity_tx, activity_rx) = tokio::sync::mpsc::unbounded_channel();
    let progress_reporter = sync_progress_reporter(app_handle.clone(), Some(activity_tx));
    with_sync_db_command(
        &app_handle,
        &state,
        "Creating the cloud sync profile",
        CREATE_SYNC_PROFILE_TIMEOUT_SECS,
        Some(activity_rx),
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::create_remote_sync_profile_with_progress(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                None,
                Some(&progress_reporter),
            )
            .await
        },
    )
    .await
}

#[tauri::command]
async fn attach_remote_sync_profile(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
    profile_id: String,
) -> Result<sync_orchestrator::SyncActionResult, String> {
    let (activity_tx, activity_rx) = tokio::sync::mpsc::unbounded_channel();
    let progress_reporter = sync_progress_reporter(app_handle.clone(), Some(activity_tx));
    with_sync_db_command(
        &app_handle,
        &state,
        "Attaching the cloud sync profile",
        SYNC_COMMAND_TIMEOUT_SECS,
        Some(activity_rx),
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::attach_remote_sync_profile_with_progress(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                &profile_id,
                None,
                Some(&progress_reporter),
            )
            .await
        },
    )
    .await
}

#[tauri::command]
async fn preview_attach_remote_sync_profile(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
    profile_id: String,
) -> Result<sync_orchestrator::AttachPreviewResult, String> {
    with_sync_db_command(
        &app_handle,
        &state,
        "Preparing the cloud profile attach preview",
        SYNC_COMMAND_TIMEOUT_SECS,
        None,
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::preview_attach_remote_sync_profile(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                &profile_id,
            )
            .await
        },
    )
    .await
}

#[tauri::command]
async fn run_sync(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
) -> Result<sync_orchestrator::SyncActionResult, String> {
    let (activity_tx, activity_rx) = tokio::sync::mpsc::unbounded_channel();
    let progress_reporter = sync_progress_reporter(app_handle.clone(), Some(activity_tx));
    with_sync_db_command(
        &app_handle,
        &state,
        "Syncing with the cloud",
        SYNC_COMMAND_TIMEOUT_SECS,
        Some(activity_rx),
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::run_sync_with_progress(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                Some(&progress_reporter),
            )
            .await
        },
    )
    .await
}

#[tauri::command]
async fn replace_local_from_remote(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
) -> Result<sync_orchestrator::SyncActionResult, String> {
    let (activity_tx, activity_rx) = tokio::sync::mpsc::unbounded_channel();
    let progress_reporter = sync_progress_reporter(app_handle.clone(), Some(activity_tx));
    with_sync_db_command(
        &app_handle,
        &state,
        "Replacing local data from the cloud",
        RECOVERY_SYNC_TIMEOUT_SECS,
        Some(activity_rx),
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::replace_local_from_remote_with_progress(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                Some(&progress_reporter),
            )
            .await
        },
    )
    .await
}

#[tauri::command]
async fn force_publish_local_as_remote(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
) -> Result<sync_orchestrator::SyncActionResult, String> {
    let (activity_tx, activity_rx) = tokio::sync::mpsc::unbounded_channel();
    let progress_reporter = sync_progress_reporter(app_handle.clone(), Some(activity_tx));
    with_sync_db_command(
        &app_handle,
        &state,
        "Force publishing local data to the cloud",
        RECOVERY_SYNC_TIMEOUT_SECS,
        Some(activity_rx),
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::force_publish_local_as_remote_with_progress(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                Some(&progress_reporter),
            )
            .await
        },
    )
    .await
}

#[tauri::command]
fn get_sync_conflicts(
    app_handle: tauri::AppHandle,
) -> Result<Vec<sync_orchestrator::SyncConflictView>, String> {
    let app_dir = db::get_data_dir(&app_handle);
    sync_orchestrator::get_sync_conflicts(&app_dir)
}

#[tauri::command]
async fn resolve_sync_conflict(
    app_handle: tauri::AppHandle,
    state: State<'_, DbState>,
    conflict_index: usize,
    conflict_token: String,
    resolution: sync_orchestrator::SyncConflictResolution,
) -> Result<sync_orchestrator::SyncActionResult, String> {
    with_sync_db_command(
        &app_handle,
        &state,
        "Resolving the sync conflict",
        SYNC_COMMAND_TIMEOUT_SECS,
        None,
        move |app_dir, conn, config, token_store| async move {
            sync_orchestrator::resolve_sync_conflict(
                &app_dir,
                &conn,
                &config,
                token_store.as_ref(),
                conflict_index,
                conflict_token,
                resolution,
            )
            .await
        },
    )
    .await
}

/// Signs out and unlinks this device from its cloud profile. Local data stays.
#[tauri::command]
fn auth_sign_out(app_handle: tauri::AppHandle) -> Result<(), String> {
    let app_dir = db::get_data_dir(&app_handle);
    sync_auth::sign_out(&app_dir, sync_token_store(&app_dir).as_ref())
}

/// Permanently deletes the signed-in account and all of its cloud data, after
/// re-checking the password. Local data on this device is kept.
#[tauri::command]
async fn auth_delete_account(app_handle: tauri::AppHandle, password: String) -> Result<(), String> {
    let app_dir = db::get_data_dir(&app_handle);
    let config = firebase_config()?;
    let token_store = sync_token_store(&app_dir);
    // No sync may run while the account's data is being deleted.
    let _sync_guard = sync_state::acquire_sync_lock(&app_dir)?;
    let fresh = sync_auth::reauthenticate(&config, token_store.as_ref(), &password).await?;
    let client = sync_firebase::FirebaseSyncClient::new(config.clone())?;
    client
        .delete_all_account_data(token_store.as_ref())
        .await
        .map_err(|e| format!("Could not delete your cloud data: {e}"))?;
    sync_auth::delete_account(&config, token_store.as_ref(), &fresh).await?;
    sync_auth::sign_out_locked(&app_dir, token_store.as_ref())
}

#[tauri::command]
fn get_startup_error(state: State<'_, StartupState>) -> Option<String> {
    match &*state
        .mode
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        StartupMode::Blocked(error) => Some(error.clone()),
        StartupMode::Ready | StartupMode::RecoveryRequired(_) => None,
    }
}

#[tauri::command]
fn get_database_recovery_plan(
    state: State<'_, StartupState>,
) -> Option<database_recovery::DatabaseRecoveryPlan> {
    match &*state
        .mode
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
    {
        StartupMode::RecoveryRequired(session) => Some(session.plan.clone()),
        StartupMode::Ready | StartupMode::Blocked(_) => None,
    }
}

#[tauri::command]
fn apply_database_recovery(
    app_handle: tauri::AppHandle,
    db_state: State<'_, DbState>,
    startup_state: State<'_, StartupState>,
    request: database_recovery::ApplyDatabaseRecoveryRequest,
) -> Result<database_recovery::DatabaseRecoveryResult, String> {
    let mut mode = startup_state
        .mode
        .lock()
        .map_err(|error| error.to_string())?;
    let session = match &*mode {
        StartupMode::RecoveryRequired(session) => session.clone(),
        StartupMode::Ready => return Err("The database does not require recovery.".to_string()),
        StartupMode::Blocked(error) => {
            return Err(format!("Database recovery is unavailable: {error}"));
        }
    };

    let app_dir = db::get_data_dir(&app_handle);
    let recovery_dir = match &session.target {
        database_recovery::DatabaseRecoveryTarget::ActiveDatabase => app_dir.clone(),
        database_recovery::DatabaseRecoveryTarget::StagedFullBackup { staging_dir, .. } => {
            staging_dir.clone()
        }
    };
    let _sync_guard = match &session.target {
        database_recovery::DatabaseRecoveryTarget::ActiveDatabase => None,
        database_recovery::DatabaseRecoveryTarget::StagedFullBackup { .. } => {
            Some(sync_state::acquire_sync_lock(&app_dir)?)
        }
    };
    match database_recovery::apply_database_recovery(&recovery_dir, &session.plan, request) {
        Ok(applied) => {
            let result = match &session.target {
                database_recovery::DatabaseRecoveryTarget::ActiveDatabase => {
                    *db_state.conn.lock().map_err(|error| error.to_string())? = applied.connection;
                    applied.result
                }
                database_recovery::DatabaseRecoveryTarget::StagedFullBackup {
                    staging_dir,
                    local_storage,
                } => {
                    let mut result = applied.result;
                    drop(applied.connection);
                    let staged_result = (|| {
                        database_recovery::preserve_safety_backup(&app_dir, &mut result)?;
                        let prepared = backup::PreparedFullBackup {
                            staging_dir: staging_dir.clone(),
                            local_storage: local_storage.clone(),
                        };
                        let imported_local_storage = {
                            let mut connection =
                                db_state.conn.lock().map_err(|error| error.to_string())?;
                            backup::install_prepared_full_backup(
                                &app_dir,
                                &mut connection,
                                &prepared,
                            )?
                        };
                        Ok::<String, String>(imported_local_storage)
                    })();
                    let imported_local_storage = match staged_result {
                        Ok(local_storage) => local_storage,
                        Err(error) => {
                            let _ = std::fs::remove_dir_all(staging_dir);
                            *mode = StartupMode::Ready;
                            return Err(format!(
                                "{error} The staged import was closed safely; import the original backup again to retry."
                            ));
                        }
                    };
                    result.local_storage = Some(imported_local_storage);
                    result
                }
            };
            *mode = StartupMode::Ready;
            Ok(result)
        }
        Err(error) => {
            if let Ok(Some(updated_plan)) = database_recovery::analyze_database(&recovery_dir) {
                *mode = StartupMode::RecoveryRequired(database_recovery::DatabaseRecoverySession {
                    plan: updated_plan,
                    target: session.target,
                });
            }
            Err(error)
        }
    }
}

#[tauri::command]
fn get_local_http_api_status(state: State<'_, LocalHttpApiState>) -> LocalHttpApiStatus {
    let runtime = state.inner.lock().unwrap();
    local_http_api_status_from_runtime(&runtime)
}

#[tauri::command]
async fn save_local_http_api_config(
    app_handle: tauri::AppHandle,
    db_state: State<'_, DbState>,
    api_state: State<'_, LocalHttpApiState>,
    config: LocalHttpApiConfig,
) -> Result<LocalHttpApiStatus, String> {
    apply_local_http_api_config(app_handle, db_state.conn.clone(), &api_state, config, true).await
}

pub fn get_username_logic() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "User".to_string())
}

#[cfg(windows)]
fn set_app_user_model_id(id: &str) {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let _ = unsafe { SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(id)) };
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    #[cfg(windows)]
    set_app_user_model_id(context.config().identifier.as_str());

    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_opener::init());

    #[cfg(desktop)]
    if window_management_enabled() {
        builder = builder.plugin(tauri_plugin_window_state::Builder::default().build());
    }

    builder
        .setup(|app| {
            let app_dir = db::get_data_dir(app.handle());
            let user_db_path = app_dir.join("kechimochi_user.db");

            #[cfg(desktop)]
            let lock_startup_error =
                match instance_lock::acquire_instance_lock(
                    &app_dir,
                    instance_lock::InstanceKind::Desktop,
                ) {
                    Ok(guard) => {
                        app.manage(guard);
                        None
                    }
                    Err(error) => Some(error.to_string()),
                };
            #[cfg(not(desktop))]
            let lock_startup_error: Option<String> = None;

            let (conn, startup_mode) = if let Some(error) = lock_startup_error {
                (
                    rusqlite::Connection::open_in_memory().unwrap(),
                    StartupMode::Blocked(error),
                )
            } else if user_db_path.exists() {
                match database_recovery::open_database(app_dir, None) {
                    Ok(database_recovery::DatabaseOpenOutcome::Ready(conn)) => {
                        (conn, StartupMode::Ready)
                    }
                    Ok(database_recovery::DatabaseOpenOutcome::RecoveryRequired(plan)) => (
                        rusqlite::Connection::open_in_memory().unwrap(),
                        StartupMode::RecoveryRequired(
                            database_recovery::DatabaseRecoverySession::active_database(plan),
                        ),
                    ),
                    Err(err) => {
                        let error_message = format!(
                            "AichiMochi could not open this database safely.\n\n{}\n\nUse a newer version of the app that supports this database schema.",
                            err
                        );

                        (
                            rusqlite::Connection::open_in_memory().unwrap(),
                            StartupMode::Blocked(error_message),
                        )
                    }
                }
            } else {
                // If no user DB exists, start with a temporary in-memory db.
                // The frontend will force the user to create an initial profile and call initialize_user_db.
                (
                    rusqlite::Connection::open_in_memory().unwrap(),
                    StartupMode::Ready,
                )
            };
            let startup_blocked = !matches!(startup_mode, StartupMode::Ready);
            let db_conn = Arc::new(Mutex::new(conn));
            app.manage(DbState {
                conn: db_conn.clone(),
            });
            app.manage(StartupState {
                mode: Mutex::new(startup_mode),
            });
            let local_http_api_config = if startup_blocked {
                LocalHttpApiConfig::default()
            } else {
                load_local_http_api_config(app.handle())
            };
            let local_http_api_state = LocalHttpApiState::new(local_http_api_config.clone());
            app.manage(local_http_api_state.clone());
            if local_http_api_config.enabled && local_http_api_supported() {
                let app_handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let _transition = local_http_api_state.transition.lock().await;
                    if local_http_api_state.inner.lock().unwrap().revision != 0 {
                        return;
                    }
                    match start_local_http_api_server(
                        app_handle,
                        db_conn,
                        &local_http_api_config,
                    )
                    .await
                    {
                        Ok(server) => {
                            let mut runtime = local_http_api_state.inner.lock().unwrap();
                            runtime.server = Some(server);
                            runtime.last_error = None;
                        }
                        Err(error) => {
                            let mut runtime = local_http_api_state.inner.lock().unwrap();
                            runtime.last_error = Some(error);
                        }
                    }
                });
            }
            #[cfg(desktop)]
            if window_management_enabled() {
                // Only clamp and center on first launch (no saved window state yet).
                // Once the plugin has written its state file, it owns size/position restore.
                let state_file = app
                    .path()
                    .app_config_dir()
                    .map(|directory| directory.join(tauri_plugin_window_state::DEFAULT_FILENAME));
                let is_first_launch = state_file.map_or(true, |path| !path.exists());
                if is_first_launch {
                    if let Some(window) = app.get_webview_window("main") {
                        if let Ok(Some(monitor)) = window.current_monitor() {
                            let work = monitor.work_area(); // tauri 2.10 — Rect of usable area (taskbar excluded)
                            let margin = 32_u32; // breathing room
                            if let Ok(outer) = window.outer_size() {
                                let (new_w, new_h) = clamp_size_to_work_area(
                                    outer.width,
                                    outer.height,
                                    work.size.width,
                                    work.size.height,
                                    margin,
                                );
                                if new_w != outer.width || new_h != outer.height {
                                    let _ =
                                        window.set_size(tauri::PhysicalSize::new(new_w, new_h));
                                }
                            }
                            let _ = window.center();
                        }
                    }
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_all_media,
            add_media,
            update_media,
            delete_media,
            add_log,
            delete_log,
            update_log,
            get_logs,
            get_heatmap,
            get_dashboard_snapshot,
            get_dashboard_range,
            get_dashboard_heatmap_year,
            get_dashboard_recent_logs,
            get_library_snapshot,
            import_csv,
            analyze_activity_csv,
            apply_activity_import,
            export_csv,
            export_media_csv,
            analyze_media_csv,
            apply_media_import,
            initialize_user_db,
            clear_activities,
            wipe_everything,
            get_logs_for_media,
            get_timeline_events,
            get_timeline_page,
            get_timeline_buckets,
            get_milestones,
            add_milestone,
            delete_milestone,
            update_milestone,
            export_milestones_csv,
            import_milestones_csv,
            delete_milestones_for_media,
            upload_cover_image,
            read_file_bytes,
            save_binary_file,
            fetch_remote_bytes,
            fetch_external_json,
            download_and_save_image,
            get_username,
            should_skip_legacy_local_profile_migration,
            get_profile_picture,
            upload_profile_picture,
            delete_profile_picture,
            get_sync_status,
            auth_get_session,
            auth_sign_up,
            auth_sign_in,
            auth_send_password_reset,
            auth_sign_out,
            auth_delete_account,
            list_remote_sync_profiles,
            create_remote_sync_profile,
            preview_attach_remote_sync_profile,
            attach_remote_sync_profile,
            run_sync,
            replace_local_from_remote,
            force_publish_local_as_remote,
            get_sync_conflicts,
            resolve_sync_conflict,
            clear_sync_backups,
            get_startup_error,
            get_database_recovery_plan,
            apply_database_recovery,
            get_local_http_api_status,
            save_local_http_api_config,
            set_setting,
            get_setting,
            backup::export_full_backup,
            backup::import_full_backup
        ])
        .run(context)
        .expect("error while running tauri application");
}

#[cfg(test)]
mod local_http_api_config_tests {
    use super::normalize_cors_origin;

    #[test]
    fn cors_origin_normalization_preserves_valid_ipv6_brackets() {
        assert_eq!(
            normalize_cors_origin("http://[::1]:4173").unwrap(),
            "http://[::1]:4173"
        );
    }

    #[test]
    fn cors_origin_normalization_rejects_paths() {
        assert!(normalize_cors_origin("https://example.com/not-an-origin").is_err());
    }

    #[test]
    fn cors_origin_normalization_rejects_credentials() {
        assert!(normalize_cors_origin("https://user:secret@example.com").is_err());
    }
}

#[cfg(all(test, desktop))]
mod window_clamp_tests {
    use super::clamp_size_to_work_area;

    #[test]
    fn shrinks_a_window_larger_than_the_work_area() {
        // 1280x1200 window on a 1080p work area (taskbar excluded), 32px margin.
        assert_eq!(
            clamp_size_to_work_area(1280, 1200, 1280, 1040, 32),
            (1248, 1008)
        );
    }

    #[test]
    fn leaves_a_window_that_already_fits_unchanged() {
        // 1280x860 default on a 1440p work area has room to spare.
        assert_eq!(
            clamp_size_to_work_area(1280, 860, 2560, 1440, 32),
            (1280, 860)
        );
    }

    #[test]
    fn clamps_only_the_overflowing_dimension() {
        // Width fits, height overflows.
        assert_eq!(
            clamp_size_to_work_area(1280, 1200, 2560, 1040, 32),
            (1280, 1008)
        );
    }

    #[test]
    fn does_not_underflow_when_the_work_area_is_smaller_than_the_margin() {
        assert_eq!(clamp_size_to_work_area(800, 600, 16, 16, 32), (0, 0));
    }
}

#[cfg(test)]
mod command_permission_tests {
    use std::collections::BTreeSet;

    /// Every command in `generate_handler!` must be in the app permission set,
    /// or the frontend gets "<command> not allowed. Command not found" at runtime.
    #[test]
    fn every_registered_command_is_allowed_and_nothing_stale_is() {
        let lib = include_str!("lib.rs");
        let start =
            lib.find("generate_handler![").expect("handler list") + "generate_handler![".len();
        let end = start + lib[start..].find(']').expect("handler list end");
        let registered: BTreeSet<&str> = lib[start..end]
            .split(',')
            .map(|entry| entry.trim().rsplit("::").next().unwrap_or("").trim())
            .filter(|name| !name.is_empty())
            .collect();

        let permissions = include_str!("../permissions/main.toml");
        let allow = &permissions[permissions.find("commands.allow").expect("allow list")..];
        let allowed: BTreeSet<&str> = allow[..allow.find(']').expect("allow list end")]
            .split('"')
            .skip(1)
            .step_by(2)
            .collect();

        let missing: Vec<_> = registered.difference(&allowed).collect();
        let stale: Vec<_> = allowed.difference(&registered).collect();
        assert!(
            missing.is_empty(),
            "commands missing from permissions/main.toml: {missing:?}"
        );
        assert!(
            stale.is_empty(),
            "permissions/main.toml allows unknown commands: {stale:?}"
        );
    }
}
