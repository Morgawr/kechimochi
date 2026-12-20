//! Firebase storage backend for cloud sync.
//!
//! Layout, all scoped to the signed-in user's uid (see `firestore.rules` and
//! `storage.rules`):
//!
//! - Firestore `users/{uid}/profiles/{profileId}`: the profile manifest. Writes
//!   are compare-and-swap on the document's `updateTime`.
//! - Storage `users/{uid}/profiles/{profileId}/snapshots/{snapshotId}.json.gz`:
//!   immutable gzipped snapshots.
//! - Storage `users/{uid}/blobs/{sha256}`: content-addressed cover images.
//!
//! Everything is plain HTTPS through `reqwest`, so desktop, Android and iOS share
//! this code and no native Firebase SDK is needed.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use futures::StreamExt;
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use url::Url;

use crate::sync_auth::{self, FirebaseConfig, SecureTokenStore};
use crate::sync_remote::{
    archive_snapshot, compute_sha256_hex, manifest_file_name, next_remote_generation,
    parse_archived_snapshot, validate_cover_blob_size, validate_remote_manifest_compatibility,
    ManifestWriteOutcome, RemoteManifestFile, RemoteObjectMetadata, RemoteSyncManifest,
    RemoteSyncStore, UploadedSnapshot, MAX_SYNC_COVER_BLOB_BYTES,
};
use crate::sync_snapshot::SyncSnapshot;

const APP_USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));
const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const HTTP_REQUEST_TIMEOUT_SECS: u64 = 300;
const MAX_JSON_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SNAPSHOT_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;
const MAX_ERROR_RESPONSE_BYTES: usize = 64 * 1024;
const FIRESTORE_PAGE_SIZE: &str = "100";
const STORAGE_PAGE_SIZE: &str = "1000";
const MANIFEST_FIELD: &str = "manifest_json";
const SNAPSHOT_CONTENT_TYPE: &str = "application/gzip";
const BLOB_CONTENT_TYPE: &str = "application/octet-stream";

#[derive(Debug, Clone)]
pub struct FirebaseSyncClient {
    config: FirebaseConfig,
    http: reqwest::Client,
}

/// A failed Firebase request: HTTP status plus the API's error status string
/// (e.g. `FAILED_PRECONDITION`) when the body carried one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FirebaseHttpError {
    status: StatusCode,
    api_status: Option<String>,
    message: String,
}

impl FirebaseHttpError {
    fn is_not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND
    }

    /// The write lost a compare-and-swap race.
    fn is_precondition_failure(&self) -> bool {
        matches!(
            self.api_status.as_deref(),
            Some("FAILED_PRECONDITION" | "ALREADY_EXISTS" | "ABORTED")
        ) || self.status == StatusCode::PRECONDITION_FAILED
            || self.status == StatusCode::CONFLICT
    }
}

impl From<FirebaseHttpError> for String {
    fn from(error: FirebaseHttpError) -> Self {
        error.message
    }
}

#[derive(Debug, Deserialize)]
struct FirestoreDocument {
    name: String,
    #[serde(default)]
    fields: BTreeMap<String, Value>,
    #[serde(default, rename = "updateTime")]
    update_time: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FirestoreListResponse {
    #[serde(default)]
    documents: Vec<FirestoreDocument>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StorageObject {
    name: String,
    #[serde(default)]
    size: Option<Value>,
    #[serde(default, rename = "contentType")]
    content_type: Option<String>,
    #[serde(default)]
    updated: Option<String>,
}

#[derive(Debug, Deserialize)]
struct StorageListResponse {
    #[serde(default)]
    items: Vec<StorageObject>,
    #[serde(default, rename = "nextPageToken")]
    next_page_token: Option<String>,
}

impl FirebaseSyncClient {
    pub fn new(config: FirebaseConfig) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .user_agent(APP_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .timeout(Duration::from_secs(HTTP_REQUEST_TIMEOUT_SECS))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { config, http })
    }

    async fn credentials(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<(String, String), String> {
        sync_auth::get_valid_id_token(&self.config, token_store).await
    }

    // ── Paths and URLs ──────────────────────────────────────────────────────

    fn documents_root(&self) -> String {
        format!(
            "{}/projects/{}/databases/(default)/documents",
            self.config.firestore_base_url.trim_end_matches('/'),
            self.config.project_id
        )
    }

    fn profiles_collection_url(&self, uid: &str) -> String {
        format!("{}/users/{uid}/profiles", self.documents_root())
    }

    fn profile_document_url(&self, uid: &str, profile_id: &str) -> String {
        format!("{}/{profile_id}", self.profiles_collection_url(uid))
    }

    fn storage_objects_url(&self) -> String {
        format!(
            "{}/b/{}/o",
            self.config.storage_base_url.trim_end_matches('/'),
            self.config.storage_bucket
        )
    }

    fn storage_object_url(&self, object_name: &str) -> String {
        format!(
            "{}/{}",
            self.storage_objects_url(),
            encode_object_name(object_name)
        )
    }

    // ── HTTP ────────────────────────────────────────────────────────────────

    async fn send(
        &self,
        method: Method,
        url: &str,
        id_token: &str,
        body: Option<(Vec<u8>, &str)>,
        max_bytes: usize,
    ) -> Result<Vec<u8>, FirebaseHttpError> {
        let mut request = self.http.request(method, url).bearer_auth(id_token);
        if let Some((bytes, content_type)) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(bytes);
        }
        let response = request.send().await.map_err(|e| FirebaseHttpError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            api_status: None,
            message: format!("Could not reach Firebase: {e}"),
        })?;
        let status = response.status();
        if status.is_success() {
            return read_bounded(response, max_bytes)
                .await
                .map_err(|message| FirebaseHttpError {
                    status,
                    api_status: None,
                    message,
                });
        }

        let body = read_bounded(response, MAX_ERROR_RESPONSE_BYTES)
            .await
            .unwrap_or_default();
        let parsed = serde_json::from_slice::<Value>(&body).ok();
        let api_status = parsed
            .as_ref()
            .and_then(|value| value.pointer("/error/status"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let detail = parsed
            .as_ref()
            .and_then(|value| value.pointer("/error/message"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(&body).trim().to_string());
        let message = match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => format!(
                "Firebase refused access ({status}). Sign out and sign in again if this persists. {detail}"
            ),
            _ => format!("Firebase request failed ({status}): {detail}"),
        };
        Err(FirebaseHttpError {
            status,
            api_status,
            message,
        })
    }

    async fn send_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: Method,
        url: &str,
        id_token: &str,
        body: Option<&Value>,
    ) -> Result<T, FirebaseHttpError> {
        let body = body.map(|value| (value.to_string().into_bytes(), "application/json"));
        let bytes = self
            .send(method, url, id_token, body, MAX_JSON_RESPONSE_BYTES)
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| FirebaseHttpError {
            status: StatusCode::OK,
            api_status: None,
            message: format!("Unexpected Firebase response: {e}"),
        })
    }

    // ── Firestore manifests ─────────────────────────────────────────────────

    async fn get_manifest_document(
        &self,
        uid: &str,
        id_token: &str,
        profile_id: &str,
    ) -> Result<Option<RemoteManifestFile>, String> {
        validate_path_segment("profile id", profile_id)?;
        let url = self.profile_document_url(uid, profile_id);
        match self
            .send_json::<FirestoreDocument>(Method::GET, &url, id_token, None)
            .await
        {
            Ok(document) => parse_manifest_document(document, profile_id).map(Some),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn write_manifest_document(
        &self,
        uid: &str,
        id_token: &str,
        manifest: &RemoteSyncManifest,
        expected_update_time: Option<&str>,
    ) -> Result<(), FirebaseHttpError> {
        validate_path_segment("profile id", &manifest.profile_id).map_err(|message| {
            FirebaseHttpError {
                status: StatusCode::BAD_REQUEST,
                api_status: None,
                message,
            }
        })?;
        let manifest_json = serde_json::to_string(manifest).map_err(|e| FirebaseHttpError {
            status: StatusCode::BAD_REQUEST,
            api_status: None,
            message: e.to_string(),
        })?;
        // The precondition goes through `documents:commit`: it is applied
        // atomically with the write, and (unlike PATCH query parameters) the
        // emulator honours it too.
        let precondition = match expected_update_time {
            Some(update_time) => json!({ "updateTime": update_time }),
            None => json!({ "exists": false }),
        };
        let body = json!({
            "writes": [{
                "update": {
                    "name": format!(
                        "projects/{}/databases/(default)/documents/users/{uid}/profiles/{}",
                        self.config.project_id, manifest.profile_id
                    ),
                    "fields": {
                        MANIFEST_FIELD: { "stringValue": manifest_json },
                        "remote_generation": { "integerValue": manifest.remote_generation.to_string() },
                        "snapshot_id": { "stringValue": manifest.snapshot_id },
                        "updated_at": { "stringValue": manifest.updated_at },
                    }
                },
                "currentDocument": precondition,
            }]
        });
        let commit_url = format!("{}:commit", self.documents_root());
        self.send_json::<Value>(Method::POST, &commit_url, id_token, Some(&body))
            .await
            .map(|_| ())
    }

    async fn list_manifest_documents(
        &self,
        uid: &str,
        id_token: &str,
    ) -> Result<Vec<FirestoreDocument>, String> {
        let mut documents = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url =
                Url::parse(&self.profiles_collection_url(uid)).map_err(|e| e.to_string())?;
            url.query_pairs_mut()
                .append_pair("pageSize", FIRESTORE_PAGE_SIZE);
            if let Some(token) = page_token.as_deref() {
                url.query_pairs_mut().append_pair("pageToken", token);
            }
            let page: FirestoreListResponse = match self
                .send_json(Method::GET, url.as_str(), id_token, None)
                .await
            {
                Ok(page) => page,
                Err(error) if error.is_not_found() => break,
                Err(error) => return Err(error.into()),
            };
            documents.extend(page.documents);
            match page.next_page_token.filter(|token| !token.is_empty()) {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
        Ok(documents)
    }

    // ── Storage objects ─────────────────────────────────────────────────────

    async fn object_metadata(
        &self,
        id_token: &str,
        object_name: &str,
    ) -> Result<Option<RemoteObjectMetadata>, String> {
        match self
            .send_json::<StorageObject>(
                Method::GET,
                &self.storage_object_url(object_name),
                id_token,
                None,
            )
            .await
        {
            Ok(object) => Ok(Some(object_metadata(object))),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn upload_object(
        &self,
        id_token: &str,
        object_name: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<RemoteObjectMetadata, String> {
        let mut url = Url::parse(&self.storage_objects_url()).map_err(|e| e.to_string())?;
        url.query_pairs_mut()
            .append_pair("uploadType", "media")
            .append_pair("name", object_name);
        let response = self
            .send(
                Method::POST,
                url.as_str(),
                id_token,
                Some((bytes, content_type)),
                MAX_JSON_RESPONSE_BYTES,
            )
            .await
            .map_err(String::from)?;
        let object: StorageObject = serde_json::from_slice(&response)
            .map_err(|e| format!("Unexpected Firebase Storage response: {e}"))?;
        Ok(object_metadata(object))
    }

    async fn download_object(
        &self,
        id_token: &str,
        object_name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let mut url =
            Url::parse(&self.storage_object_url(object_name)).map_err(|e| e.to_string())?;
        url.query_pairs_mut().append_pair("alt", "media");
        self.send(Method::GET, url.as_str(), id_token, None, max_bytes)
            .await
            .map_err(String::from)
    }

    async fn delete_object(&self, id_token: &str, object_name: &str) -> Result<(), String> {
        match self
            .send(
                Method::DELETE,
                &self.storage_object_url(object_name),
                id_token,
                None,
                MAX_JSON_RESPONSE_BYTES,
            )
            .await
        {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    async fn list_objects(
        &self,
        id_token: &str,
        prefix: &str,
    ) -> Result<Vec<StorageObject>, String> {
        let mut objects = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url = Url::parse(&self.storage_objects_url()).map_err(|e| e.to_string())?;
            url.query_pairs_mut()
                .append_pair("prefix", prefix)
                .append_pair("maxResults", STORAGE_PAGE_SIZE);
            if let Some(token) = page_token.as_deref() {
                url.query_pairs_mut().append_pair("pageToken", token);
            }
            let page: StorageListResponse = self
                .send_json(Method::GET, url.as_str(), id_token, None)
                .await
                .map_err(String::from)?;
            objects.extend(page.items);
            match page.next_page_token.filter(|token| !token.is_empty()) {
                Some(token) => page_token = Some(token),
                None => break,
            }
        }
        Ok(objects)
    }

    // ── Operations used by the sync engine ─────────────────────────────────

    async fn list_profiles_impl(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<Vec<RemoteManifestFile>, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        let mut manifests = Vec::new();
        for document in self.list_manifest_documents(&uid, &id_token).await? {
            let profile_id = document_id(&document.name).to_string();
            let manifest = parse_manifest_document(document, &profile_id)?;
            validate_remote_manifest_compatibility(&manifest.manifest)?;
            manifests.push(manifest);
        }
        manifests.sort_by(|left, right| {
            left.manifest
                .profile_name
                .cmp(&right.manifest.profile_name)
                .then_with(|| left.manifest.profile_id.cmp(&right.manifest.profile_id))
        });
        Ok(manifests)
    }

    async fn read_manifest_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        profile_id: &str,
    ) -> Result<Option<RemoteManifestFile>, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        let manifest = self
            .get_manifest_document(&uid, &id_token, profile_id)
            .await?;
        if let Some(manifest) = manifest.as_ref() {
            validate_remote_manifest_compatibility(&manifest.manifest)?;
        }
        Ok(manifest)
    }

    async fn upsert_manifest_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        manifest: &RemoteSyncManifest,
    ) -> Result<ManifestWriteOutcome, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        let profile_id = manifest.profile_id.as_str();
        let existing = self
            .get_manifest_document(&uid, &id_token, profile_id)
            .await?;

        if let Some(existing) = existing.as_ref() {
            if manifest.remote_generation
                != next_remote_generation(existing.manifest.remote_generation)?
            {
                return Ok(ManifestWriteOutcome {
                    file: existing.file.clone(),
                    written_manifest: manifest.clone(),
                    confirmed_manifest: existing.manifest.clone(),
                    race_won: false,
                });
            }
        } else if manifest.remote_generation != 1 {
            return Err(format!(
                "Cannot create the manifest for profile '{profile_id}' at generation {}; the first generation must be 1",
                manifest.remote_generation
            ));
        }

        let expected_update_time = existing.as_ref().map(|remote| remote.etag.as_str());
        if let Err(error) = self
            .write_manifest_document(&uid, &id_token, manifest, expected_update_time)
            .await
        {
            if !error.is_precondition_failure() {
                return Err(error.into());
            }
        }

        let confirmed = self
            .get_manifest_document(&uid, &id_token, profile_id)
            .await?
            .ok_or_else(|| {
                format!("The manifest for profile '{profile_id}' disappeared after a write")
            })?;
        Ok(ManifestWriteOutcome {
            file: confirmed.file.clone(),
            written_manifest: manifest.clone(),
            race_won: confirmed.manifest.snapshot_id == manifest.snapshot_id
                && confirmed.manifest.remote_generation == manifest.remote_generation,
            confirmed_manifest: confirmed.manifest,
        })
    }

    async fn upload_snapshot_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        profile_id: &str,
        snapshot: &SyncSnapshot,
    ) -> Result<UploadedSnapshot, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        let object_name = snapshot_object_name(&uid, profile_id, &snapshot.snapshot_id)?;
        let archive = archive_snapshot(snapshot)?;
        // Snapshots are immutable and named by id: an existing object is this one.
        if let Some(file) = self.object_metadata(&id_token, &object_name).await? {
            return Ok(UploadedSnapshot {
                file,
                snapshot_sha256: archive.sha256,
            });
        }
        let file = self
            .upload_object(
                &id_token,
                &object_name,
                archive.gzipped_bytes,
                SNAPSHOT_CONTENT_TYPE,
            )
            .await?;
        Ok(UploadedSnapshot {
            file,
            snapshot_sha256: archive.sha256,
        })
    }

    async fn download_snapshot_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        profile_id: &str,
        snapshot_id: &str,
        expected_sha256: &str,
    ) -> Result<SyncSnapshot, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        let object_name = snapshot_object_name(&uid, profile_id, snapshot_id)?;
        let bytes = self
            .download_object(&id_token, &object_name, MAX_SNAPSHOT_ARCHIVE_BYTES)
            .await
            .map_err(|e| format!("Failed to download snapshot '{snapshot_id}': {e}"))?;
        parse_archived_snapshot(&bytes, expected_sha256)
    }

    async fn list_blob_files_impl(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<BTreeMap<String, RemoteObjectMetadata>, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        let prefix = blob_prefix(&uid);
        Ok(self
            .list_objects(&id_token, &prefix)
            .await?
            .into_iter()
            .filter_map(|object| {
                let hash = object.name.strip_prefix(&prefix)?.to_string();
                is_sha256_hex(&hash).then(|| (hash, object_metadata(object)))
            })
            .collect())
    }

    async fn upload_blob_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        sha256: &str,
        bytes: &[u8],
        check_existing: bool,
    ) -> Result<RemoteObjectMetadata, String> {
        validate_cover_blob_size(bytes)?;
        if !is_sha256_hex(sha256) {
            return Err(format!("'{sha256}' is not a valid cover blob hash"));
        }
        let actual_sha256 = compute_sha256_hex(bytes);
        if actual_sha256 != sha256 {
            return Err(format!(
                "Blob upload hash mismatch (expected {sha256}, got {actual_sha256})"
            ));
        }
        let (id_token, uid) = self.credentials(token_store).await?;
        let object_name = format!("{}{sha256}", blob_prefix(&uid));
        if check_existing {
            if let Some(existing) = self.object_metadata(&id_token, &object_name).await? {
                return Ok(existing);
            }
        }
        self.upload_object(&id_token, &object_name, bytes.to_vec(), BLOB_CONTENT_TYPE)
            .await
    }

    async fn download_blob_by_id_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        object_id: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        if !object_id.starts_with(&blob_prefix(&uid)) {
            return Err(format!(
                "'{object_id}' is not one of this account's cover blobs"
            ));
        }
        self.download_object(
            &id_token,
            object_id,
            max_bytes.min(MAX_SYNC_COVER_BLOB_BYTES),
        )
        .await
    }

    /// Removes every manifest document and storage object that belongs to the
    /// signed-in account. Run before deleting the account itself.
    pub async fn delete_all_account_data(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<(), String> {
        let (id_token, uid) = self.credentials(token_store).await?;
        for object in self
            .list_objects(&id_token, &format!("users/{uid}/"))
            .await?
        {
            self.delete_object(&id_token, &object.name).await?;
        }
        for document in self.list_manifest_documents(&uid, &id_token).await? {
            let profile_id = document_id(&document.name).to_string();
            match self
                .send(
                    Method::DELETE,
                    &self.profile_document_url(&uid, &profile_id),
                    &id_token,
                    None,
                    MAX_JSON_RESPONSE_BYTES,
                )
                .await
            {
                Ok(_) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

#[allow(clippy::manual_async_fn)] // keep the trait's explicit `+ Send` futures visible
impl RemoteSyncStore for FirebaseSyncClient {
    fn list_remote_sync_profiles<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
    ) -> impl Future<Output = Result<Vec<RemoteManifestFile>, String>> + Send + 'a {
        self.list_profiles_impl(token_store)
    }

    fn read_manifest<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        profile_id: &'a str,
    ) -> impl Future<Output = Result<Option<RemoteManifestFile>, String>> + Send + 'a {
        self.read_manifest_impl(token_store, profile_id)
    }

    fn upsert_manifest_and_confirm<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        manifest: &'a RemoteSyncManifest,
    ) -> impl Future<Output = Result<ManifestWriteOutcome, String>> + Send + 'a {
        self.upsert_manifest_impl(token_store, manifest)
    }

    fn upload_snapshot<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        profile_id: &'a str,
        snapshot: &'a SyncSnapshot,
    ) -> impl Future<Output = Result<UploadedSnapshot, String>> + Send + 'a {
        self.upload_snapshot_impl(token_store, profile_id, snapshot)
    }

    fn download_snapshot<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        profile_id: &'a str,
        snapshot_id: &'a str,
        expected_sha256: &'a str,
    ) -> impl Future<Output = Result<SyncSnapshot, String>> + Send + 'a {
        self.download_snapshot_impl(token_store, profile_id, snapshot_id, expected_sha256)
    }

    fn list_blob_hashes<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
    ) -> impl Future<Output = Result<BTreeSet<String>, String>> + Send + 'a {
        async move {
            Ok(self
                .list_blob_files_impl(token_store)
                .await?
                .into_keys()
                .collect())
        }
    }

    fn list_blob_files<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
    ) -> impl Future<Output = Result<BTreeMap<String, RemoteObjectMetadata>, String>> + Send + 'a
    {
        self.list_blob_files_impl(token_store)
    }

    fn upload_blob<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        sha256: &'a str,
        bytes: &'a [u8],
    ) -> impl Future<Output = Result<RemoteObjectMetadata, String>> + Send + 'a {
        self.upload_blob_impl(token_store, sha256, bytes, true)
    }

    fn upload_blob_known_missing<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        sha256: &'a str,
        bytes: &'a [u8],
    ) -> impl Future<Output = Result<RemoteObjectMetadata, String>> + Send + 'a {
        self.upload_blob_impl(token_store, sha256, bytes, false)
    }

    fn download_blob_by_id<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        object_id: &'a str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send + 'a {
        self.download_blob_by_id_impl(token_store, object_id, max_bytes)
    }
}

// ── Pure helpers ────────────────────────────────────────────────────────────

fn parse_manifest_document(
    document: FirestoreDocument,
    profile_id: &str,
) -> Result<RemoteManifestFile, String> {
    let manifest_json = document
        .fields
        .get(MANIFEST_FIELD)
        .and_then(|value| value.get("stringValue"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("The cloud manifest for profile '{profile_id}' is malformed"))?;
    let manifest: RemoteSyncManifest = serde_json::from_str(manifest_json).map_err(|e| {
        format!("Failed to parse the cloud manifest for profile '{profile_id}': {e}")
    })?;
    if manifest.profile_id != profile_id {
        return Err(format!(
            "Cloud manifest '{profile_id}' contains profile id '{}'",
            manifest.profile_id
        ));
    }
    let update_time = document.update_time.clone().ok_or_else(|| {
        format!("The cloud manifest for profile '{profile_id}' has no update time")
    })?;
    Ok(RemoteManifestFile {
        file: RemoteObjectMetadata {
            id: document.name,
            name: manifest_file_name(profile_id),
            mime_type: Some("application/json".to_string()),
            size: None,
            modified_time: Some(update_time.clone()),
        },
        manifest,
        etag: update_time,
    })
}

fn object_metadata(object: StorageObject) -> RemoteObjectMetadata {
    let size = object.size.map(|value| match value {
        Value::String(text) => text,
        other => other.to_string(),
    });
    RemoteObjectMetadata {
        name: object
            .name
            .rsplit('/')
            .next()
            .unwrap_or(&object.name)
            .to_string(),
        id: object.name,
        mime_type: object.content_type,
        size,
        modified_time: object.updated,
    }
}

fn document_id(document_name: &str) -> &str {
    document_name.rsplit('/').next().unwrap_or(document_name)
}

fn blob_prefix(uid: &str) -> String {
    format!("users/{uid}/blobs/")
}

fn snapshot_object_name(uid: &str, profile_id: &str, snapshot_id: &str) -> Result<String, String> {
    validate_path_segment("profile id", profile_id)?;
    validate_path_segment("snapshot id", snapshot_id)?;
    Ok(format!(
        "users/{uid}/profiles/{profile_id}/snapshots/{snapshot_id}.json.gz"
    ))
}

/// Ids become path segments in Firestore and Storage, so keep them to a safe
/// character set (sync ids are generated as `prof_…`/`snap_…` with UUIDs).
fn validate_path_segment(label: &str, value: &str) -> Result<(), String> {
    let valid = !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(format!("Invalid {label} '{value}'"))
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Firebase Storage takes the whole object name as one URL path segment, so
/// `/` is encoded too.
fn encode_object_name(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len() * 3);
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

async fn read_bounded(response: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(format!("Firebase response exceeds the {limit} byte limit"));
        }
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("Firebase download failed: {e}"))?;
        if bytes.len() + chunk.len() > limit {
            return Err(format!("Firebase response exceeds the {limit} byte limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_names_are_encoded_as_one_segment() {
        assert_eq!(
            encode_object_name("users/u1/blobs/ab cd"),
            "users%2Fu1%2Fblobs%2Fab%20cd"
        );
    }

    #[test]
    fn path_segments_reject_traversal_and_separators() {
        assert!(validate_path_segment("id", "prof_123-abc").is_ok());
        assert!(validate_path_segment("id", "../other").is_err());
        assert!(validate_path_segment("id", "a/b").is_err());
        assert!(validate_path_segment("id", "").is_err());
        assert!(snapshot_object_name("u", "prof_1", "snap/../../x").is_err());
    }

    #[test]
    fn precondition_failures_are_recognized() {
        let failure = |status, api_status: Option<&str>| FirebaseHttpError {
            status,
            api_status: api_status.map(str::to_string),
            message: String::new(),
        };
        assert!(
            failure(StatusCode::BAD_REQUEST, Some("FAILED_PRECONDITION")).is_precondition_failure()
        );
        assert!(failure(StatusCode::CONFLICT, Some("ALREADY_EXISTS")).is_precondition_failure());
        assert!(
            !failure(StatusCode::BAD_REQUEST, Some("INVALID_ARGUMENT")).is_precondition_failure()
        );
        assert!(
            !failure(StatusCode::FORBIDDEN, Some("PERMISSION_DENIED")).is_precondition_failure()
        );
    }

    #[test]
    fn manifest_documents_round_trip_with_update_time_as_etag() {
        let manifest = RemoteSyncManifest::new(
            "prof_1",
            "Me",
            "snap_1",
            "abc",
            3,
            "2026-01-01T00:00:00Z",
            "dev",
        );
        let document = FirestoreDocument {
            name: "projects/p/databases/(default)/documents/users/u/profiles/prof_1".to_string(),
            fields: BTreeMap::from([(
                MANIFEST_FIELD.to_string(),
                json!({ "stringValue": serde_json::to_string(&manifest).unwrap() }),
            )]),
            update_time: Some("2026-01-01T00:00:01.5Z".to_string()),
        };
        let parsed = parse_manifest_document(document, "prof_1").unwrap();
        assert_eq!(parsed.manifest, manifest);
        assert_eq!(parsed.etag, "2026-01-01T00:00:01.5Z");
        assert_eq!(parsed.file.name, manifest_file_name("prof_1"));
    }

    #[test]
    fn manifest_documents_for_another_profile_are_rejected() {
        let manifest = RemoteSyncManifest::new("prof_other", "Me", "snap_1", "abc", 1, "t", "dev");
        let document = FirestoreDocument {
            name: "x/prof_1".to_string(),
            fields: BTreeMap::from([(
                MANIFEST_FIELD.to_string(),
                json!({ "stringValue": serde_json::to_string(&manifest).unwrap() }),
            )]),
            update_time: Some("t".to_string()),
        };
        assert!(parse_manifest_document(document, "prof_1").is_err());
    }

    #[test]
    fn storage_objects_keep_the_full_path_as_id() {
        let metadata = object_metadata(StorageObject {
            name: "users/u/blobs/abc".to_string(),
            size: Some(json!("12")),
            content_type: Some(BLOB_CONTENT_TYPE.to_string()),
            updated: None,
        });
        assert_eq!(metadata.id, "users/u/blobs/abc");
        assert_eq!(metadata.name, "abc");
        assert_eq!(metadata.size.as_deref(), Some("12"));
    }
}

/// End-to-end checks against the Firebase Emulator Suite. Skipped unless
/// `FIREBASE_EMULATOR=1`; start the emulators first:
///
/// ```text
/// firebase emulators:start --project demo-kechimochi --only auth,firestore,storage
/// FIREBASE_EMULATOR=1 FIREBASE_AUTH_EMULATOR_HOST=127.0.0.1:9099 \
///   FIRESTORE_EMULATOR_HOST=127.0.0.1:8080 FIREBASE_STORAGE_EMULATOR_HOST=127.0.0.1:9199 \
///   cargo test firebase_emulator -- --nocapture
/// ```
#[cfg(test)]
mod firebase_emulator_tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use rusqlite::Connection;
    use tempfile::TempDir;

    use super::*;
    use crate::db;
    use crate::models::{ActivityLog, Media};
    use crate::sync_auth::tests::MemoryTokenStore;
    use crate::sync_orchestrator;

    fn emulator_config() -> Option<FirebaseConfig> {
        if std::env::var("FIREBASE_EMULATOR").ok().as_deref() != Some("1") {
            eprintln!("skipping: set FIREBASE_EMULATOR=1 with the emulators running");
            return None;
        }
        Some(FirebaseConfig::from_env().expect("emulator host variables must be set"))
    }

    fn unique_email(tag: &str) -> String {
        format!("{tag}-{}@example.com", uuid::Uuid::new_v4().simple())
    }

    fn device() -> (TempDir, Arc<Mutex<Connection>>) {
        let dir = TempDir::new().unwrap();
        let conn = db::init_db(dir.path().to_path_buf(), Some("Tester")).unwrap();
        (dir, Arc::new(Mutex::new(conn)))
    }

    fn add_media_with_log(conn: &Arc<Mutex<Connection>>, title: &str, minutes: i64) {
        let conn = conn.lock().unwrap();
        let media_id = db::add_media_with_id(
            &conn,
            &Media {
                id: None,
                uid: None,
                title: title.to_string(),
                variant: String::new(),
                default_activity_type: "Reading".to_string(),
                status: "Active".to_string(),
                language: "Japanese".to_string(),
                description: String::new(),
                cover_image: String::new(),
                extra_data: "{}".to_string(),
                content_type: "Novel".to_string(),
                tracking_status: "Ongoing".to_string(),
            },
        )
        .unwrap();
        add_log(&conn, media_id, minutes);
    }

    fn add_log(conn: &Connection, media_id: i64, minutes: i64) {
        db::add_log(
            conn,
            &ActivityLog {
                id: None,
                media_id,
                duration_minutes: minutes,
                characters: 0,
                date: "2026-12-20".to_string(),
                date_precision: db::DatePrecision::Day,
                activity_type: "Reading".to_string(),
                notes: String::new(),
            },
        )
        .unwrap();
    }

    fn total_minutes(conn: &Arc<Mutex<Connection>>) -> i64 {
        db::get_logs(&conn.lock().unwrap())
            .unwrap()
            .iter()
            .map(|log| log.duration_minutes)
            .sum()
    }

    fn media_id(conn: &Arc<Mutex<Connection>>, title: &str) -> i64 {
        db::get_all_media(&conn.lock().unwrap())
            .unwrap()
            .into_iter()
            .find(|media| media.title == title)
            .and_then(|media| media.id)
            .unwrap()
    }

    fn mark_dirty(app_dir: &Path) {
        crate::sync_state::mark_sync_dirty_if_configured(app_dir).unwrap();
    }

    #[tokio::test]
    async fn firebase_emulator_two_devices_sync_through_one_account() {
        let Some(config) = emulator_config() else {
            return;
        };
        let session = MemoryTokenStore::default();
        sync_auth::sign_up(
            &config,
            &session,
            &unique_email("sync"),
            "correct horse battery",
        )
        .await
        .unwrap();

        // Device A publishes its library.
        let (dir_a, conn_a) = device();
        add_media_with_log(&conn_a, "葬送のフリーレン", 30);
        sync_orchestrator::create_remote_sync_profile(
            dir_a.path(),
            &conn_a,
            &config,
            &session,
            None,
        )
        .await
        .unwrap();

        // Device B, same account, finds and attaches the profile.
        let profiles = sync_orchestrator::list_remote_sync_profiles(&config, &session)
            .await
            .unwrap();
        assert_eq!(profiles.len(), 1);
        let (dir_b, conn_b) = device();
        sync_orchestrator::attach_remote_sync_profile(
            dir_b.path(),
            &conn_b,
            &config,
            &session,
            &profiles[0].profile_id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(total_minutes(&conn_b), 30);

        // B logs more time and syncs; A picks it up.
        {
            let id = media_id(&conn_b, "葬送のフリーレン");
            add_log(&conn_b.lock().unwrap(), id, 45);
        }
        mark_dirty(dir_b.path());
        sync_orchestrator::run_sync(dir_b.path(), &conn_b, &config, &session)
            .await
            .unwrap();
        sync_orchestrator::run_sync(dir_a.path(), &conn_a, &config, &session)
            .await
            .unwrap();
        assert_eq!(total_minutes(&conn_a), 75);
    }

    #[tokio::test]
    async fn firebase_emulator_manifest_writes_are_compare_and_swap() {
        let Some(config) = emulator_config() else {
            return;
        };
        let session = MemoryTokenStore::default();
        sync_auth::sign_up(
            &config,
            &session,
            &unique_email("cas"),
            "correct horse battery",
        )
        .await
        .unwrap();
        let client = FirebaseSyncClient::new(config.clone()).unwrap();

        let first = RemoteSyncManifest::new("prof_cas", "P", "snap_1", "aa", 1, "t1", "dev_a");
        assert!(
            client
                .upsert_manifest_and_confirm(&session, &first)
                .await
                .unwrap()
                .race_won
        );

        // Re-creating generation 1 must not overwrite the existing document.
        let rival_create =
            RemoteSyncManifest::new("prof_cas", "P", "snap_x", "bb", 1, "t2", "dev_b");
        let outcome = client
            .upsert_manifest_and_confirm(&session, &rival_create)
            .await
            .unwrap();
        assert!(!outcome.race_won);
        assert_eq!(outcome.confirmed_manifest.snapshot_id, "snap_1");

        // Two writers read generation 1; only the first write of generation 2 wins.
        let stale = client
            .read_manifest(&session, "prof_cas")
            .await
            .unwrap()
            .unwrap();
        let second = RemoteSyncManifest::new("prof_cas", "P", "snap_2", "cc", 2, "t3", "dev_a");
        assert!(
            client
                .upsert_manifest_and_confirm(&session, &second)
                .await
                .unwrap()
                .race_won
        );
        let uid = sync_auth::load_account_uid(&session).unwrap().unwrap();
        let (id_token, _) = sync_auth::get_valid_id_token(&config, &session)
            .await
            .unwrap();
        let rival = RemoteSyncManifest::new("prof_cas", "P", "snap_y", "dd", 2, "t4", "dev_b");
        let error = client
            .write_manifest_document(&uid, &id_token, &rival, Some(&stale.etag))
            .await
            .unwrap_err();
        assert!(error.is_precondition_failure(), "{error:?}");
        let current = client
            .read_manifest(&session, "prof_cas")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(current.manifest.snapshot_id, "snap_2");
    }

    #[tokio::test]
    async fn firebase_emulator_blobs_round_trip_and_account_deletion_clears_data() {
        let Some(config) = emulator_config() else {
            return;
        };
        let session = MemoryTokenStore::default();
        let email = unique_email("blob");
        sync_auth::sign_up(&config, &session, &email, "correct horse battery")
            .await
            .unwrap();
        let client = FirebaseSyncClient::new(config.clone()).unwrap();

        let bytes = b"not really a png".to_vec();
        let hash = compute_sha256_hex(&bytes);
        client.upload_blob(&session, &hash, &bytes).await.unwrap();
        // A second upload of the same content is a no-op.
        client.upload_blob(&session, &hash, &bytes).await.unwrap();
        let files = client.list_blob_files(&session).await.unwrap();
        assert_eq!(files.len(), 1);
        let downloaded = client
            .download_blob_by_id(&session, &files[&hash].id, MAX_SYNC_COVER_BLOB_BYTES)
            .await
            .unwrap();
        assert_eq!(downloaded, bytes);

        let wrong = compute_sha256_hex(b"other");
        assert!(client.upload_blob(&session, &wrong, &bytes).await.is_err());

        // Another account sees none of it.
        let other = MemoryTokenStore::default();
        sync_auth::sign_up(
            &config,
            &other,
            &unique_email("other"),
            "correct horse battery",
        )
        .await
        .unwrap();
        assert!(client.list_blob_files(&other).await.unwrap().is_empty());
        assert!(client
            .download_blob_by_id(&other, &files[&hash].id, MAX_SYNC_COVER_BLOB_BYTES)
            .await
            .is_err());

        // Account deletion wipes the cloud data and the login.
        let manifest = RemoteSyncManifest::new("prof_del", "P", "snap_1", "aa", 1, "t", "dev");
        client
            .upsert_manifest_and_confirm(&session, &manifest)
            .await
            .unwrap();
        client.delete_all_account_data(&session).await.unwrap();
        assert!(client.list_blob_files(&session).await.unwrap().is_empty());
        assert!(client
            .list_remote_sync_profiles(&session)
            .await
            .unwrap()
            .is_empty());
        sync_auth::delete_account(&config, &session, "correct horse battery")
            .await
            .unwrap();
        assert!(session.load_session().unwrap().is_none());
        let fresh = MemoryTokenStore::default();
        assert!(
            sync_auth::sign_in(&config, &fresh, &email, "correct horse battery")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn firebase_emulator_sign_in_errors_are_friendly() {
        let Some(config) = emulator_config() else {
            return;
        };
        let session = MemoryTokenStore::default();
        let email = unique_email("auth");
        sync_auth::sign_up(&config, &session, &email, "correct horse battery")
            .await
            .unwrap();
        let duplicate = sync_auth::sign_up(
            &config,
            &MemoryTokenStore::default(),
            &email,
            "another password",
        )
        .await
        .unwrap_err();
        assert!(duplicate.contains("already exists"), "{duplicate}");
        let wrong = sync_auth::sign_in(
            &config,
            &MemoryTokenStore::default(),
            &email,
            "wrong password",
        )
        .await
        .unwrap_err();
        assert!(wrong.contains("incorrect"), "{wrong}");
        sync_auth::send_password_reset(&config, &email)
            .await
            .unwrap();

        // An expired ID token is refreshed transparently.
        let mut stored = session.load_session().unwrap().unwrap();
        stored.id_token_expires_at = Some("2000-01-01T00:00:00Z".to_string());
        session.save_session(&stored).unwrap();
        let (token, uid) = sync_auth::get_valid_id_token(&config, &session)
            .await
            .unwrap();
        assert_eq!(uid, stored.uid);
        assert!(!token.is_empty());
        // The emulator can return an identical token within the same second,
        // so check that the refresh stored a new expiry instead.
        let refreshed = session.load_session().unwrap().unwrap();
        assert_ne!(refreshed.id_token_expires_at, stored.id_token_expires_at);
    }
}
