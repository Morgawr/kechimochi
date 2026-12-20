//! Firebase backend for cloud sync, using only Firestore so it runs on the
//! free (Spark) plan.
//!
//! Layout, all scoped to the signed-in user's uid (see `firestore.rules`):
//!
//! - `users/{uid}/profiles/{profileId}`: the profile manifest. Writes are
//!   compare-and-swap on the document's `updateTime`.
//! - `users/{uid}/snapshots/{profileId}.{snapshotId}`: an immutable gzipped
//!   snapshot, stored as a chunked object (below). Only the newest few per
//!   profile are kept. The collection is flat because a snapshot is uploaded
//!   before its profile's manifest document exists.
//! - `users/{uid}/blobs/{sha256}`: a content-addressed cover image, stored as a
//!   chunked object.
//!
//! A chunked object is a metadata document (`size`, `sha256`, `chunk_count`,
//! `content_type`, `complete`) plus `chunks/{00000…}` documents holding up to
//! [`CHUNK_BYTES`] each, which keeps every document under Firestore's 1 MiB
//! limit. The metadata document is written first with `complete: false`, then
//! the chunks, then `complete: true`: readers ignore incomplete objects, and
//! every chunk always has a listable parent, so deletion and pruning also find
//! leftovers of interrupted uploads (users cannot list missing documents).
//! Downloads check the size and SHA-256.
//!
//! Everything is plain HTTPS through `reqwest`, so desktop, Android and iOS share
//! this code and no native Firebase SDK is needed.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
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
const FIRESTORE_PAGE_SIZE: &str = "300";
const MANIFEST_FIELD: &str = "manifest_json";
const SNAPSHOT_CONTENT_TYPE: &str = "application/gzip";
const BLOB_CONTENT_TYPE: &str = "application/octet-stream";
/// Raw bytes per chunk document (Firestore documents are capped at 1 MiB).
const CHUNK_BYTES: usize = 768 * 1024;
/// Chunks per commit: keeps each request (base64-encoded) well under 10 MiB.
const CHUNKS_PER_COMMIT: usize = 4;
/// Chunks per batchGet: keeps each response under `MAX_JSON_RESPONSE_BYTES`.
const CHUNKS_PER_READ: usize = 8;
/// Firestore allows 500 writes per commit.
const DELETES_PER_COMMIT: usize = 400;
/// Snapshots kept per profile besides the one the manifest points at.
const SNAPSHOTS_TO_KEEP: usize = 3;
/// Field mask that matches no field, for listings that only need names.
const NAMES_ONLY_MASK: &str = "names_only_no_such_field";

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

    fn local(message: String) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            api_status: None,
            message,
        }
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
struct BatchGetEntry {
    #[serde(default)]
    found: Option<FirestoreDocument>,
    #[serde(default)]
    missing: Option<String>,
}

/// The metadata document of a chunked object.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredObject {
    metadata: RemoteObjectMetadata,
    size: usize,
    sha256: String,
    chunk_count: usize,
    complete: bool,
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

    /// Full resource name of a document, as used in request bodies.
    fn document_name(&self, path: &str) -> String {
        format!(
            "projects/{}/databases/(default)/documents/{path}",
            self.config.project_id
        )
    }

    fn document_url(&self, path: &str) -> String {
        format!("{}/{path}", self.documents_root())
    }

    /// Document path relative to the database root (`users/…`).
    fn relative_path<'n>(&self, document_name: &'n str) -> &'n str {
        let prefix = self.document_name("");
        document_name.strip_prefix(&prefix).unwrap_or(document_name)
    }

    // ── HTTP ────────────────────────────────────────────────────────────────

    async fn send_once(
        &self,
        method: Method,
        url: &str,
        id_token: &str,
        body: Option<(&[u8], &str)>,
        max_bytes: usize,
    ) -> Result<Vec<u8>, FirebaseHttpError> {
        let mut request = self.http.request(method, url).bearer_auth(id_token);
        if let Some((bytes, content_type)) = body {
            request = request
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .body(bytes.to_vec());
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
        let message = match (status, api_status.as_deref()) {
            (StatusCode::TOO_MANY_REQUESTS, _) | (_, Some("RESOURCE_EXHAUSTED")) => format!(
                "The cloud sync quota for today is used up. Sync will work again after the daily reset. {detail}"
            ),
            (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _) => format!(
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

    async fn send(
        &self,
        method: Method,
        url: &str,
        token_store: &dyn SecureTokenStore,
        body: Option<(Vec<u8>, &str)>,
        max_bytes: usize,
    ) -> Result<Vec<u8>, FirebaseHttpError> {
        let (id_token, _) =
            self.credentials(token_store)
                .await
                .map_err(|message| FirebaseHttpError {
                    status: StatusCode::UNAUTHORIZED,
                    api_status: None,
                    message,
                })?;
        let body_ref = body
            .as_ref()
            .map(|(bytes, content_type)| (bytes.as_slice(), *content_type));
        match self
            .send_once(method.clone(), url, &id_token, body_ref, max_bytes)
            .await
        {
            Err(error) if error.status == StatusCode::UNAUTHORIZED => {
                // Drop the cached ID token, refresh once (without touching the
                // sync lock), and retry this request once. HTTP 403 is not
                // retried because Firestore rules denials are not token expiry.
                let (refreshed_token, _) =
                    sync_auth::force_refresh_id_token(&self.config, token_store)
                        .await
                        .map_err(|message| FirebaseHttpError {
                            status: StatusCode::UNAUTHORIZED,
                            api_status: None,
                            message,
                        })?;
                let body_ref = body
                    .as_ref()
                    .map(|(bytes, content_type)| (bytes.as_slice(), *content_type));
                self.send_once(method, url, &refreshed_token, body_ref, max_bytes)
                    .await
            }
            other => other,
        }
    }

    async fn send_json<T: for<'de> Deserialize<'de>>(
        &self,
        method: Method,
        url: &str,
        token_store: &dyn SecureTokenStore,
        body: Option<&Value>,
    ) -> Result<T, FirebaseHttpError> {
        let body = body.map(|value| (value.to_string().into_bytes(), "application/json"));
        let bytes = self
            .send(method, url, token_store, body, MAX_JSON_RESPONSE_BYTES)
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| FirebaseHttpError {
            status: StatusCode::OK,
            api_status: None,
            message: format!("Unexpected Firebase response: {e}"),
        })
    }

    /// Applies `writes` atomically; returns the commit time.
    async fn commit(
        &self,
        token_store: &dyn SecureTokenStore,
        writes: Vec<Value>,
    ) -> Result<String, FirebaseHttpError> {
        let url = format!("{}:commit", self.documents_root());
        let response: Value = self
            .send_json(
                Method::POST,
                &url,
                token_store,
                Some(&json!({ "writes": writes })),
            )
            .await?;
        Ok(response
            .get("commitTime")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    async fn get_document(
        &self,
        token_store: &dyn SecureTokenStore,
        path: &str,
    ) -> Result<Option<FirestoreDocument>, String> {
        match self
            .send_json::<FirestoreDocument>(
                Method::GET,
                &self.document_url(path),
                token_store,
                None,
            )
            .await
        {
            Ok(document) => Ok(Some(document)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Lists a collection. With `names_only` the documents carry no fields.
    async fn list_collection(
        &self,
        token_store: &dyn SecureTokenStore,
        collection_path: &str,
        names_only: bool,
    ) -> Result<Vec<FirestoreDocument>, String> {
        let mut documents = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut url =
                Url::parse(&self.document_url(collection_path)).map_err(|e| e.to_string())?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("pageSize", FIRESTORE_PAGE_SIZE);
                if names_only {
                    query.append_pair("mask.fieldPaths", NAMES_ONLY_MASK);
                }
                if let Some(token) = page_token.as_deref() {
                    query.append_pair("pageToken", token);
                }
            }
            let page: FirestoreListResponse = match self
                .send_json(Method::GET, url.as_str(), token_store, None)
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

    async fn delete_documents(
        &self,
        token_store: &dyn SecureTokenStore,
        paths: &[String],
    ) -> Result<(), String> {
        for batch in paths.chunks(DELETES_PER_COMMIT) {
            let writes = batch
                .iter()
                .map(|path| json!({ "delete": self.document_name(path) }))
                .collect();
            self.commit(token_store, writes).await?;
        }
        Ok(())
    }

    // ── Firestore manifests ─────────────────────────────────────────────────

    async fn get_manifest_document(
        &self,
        uid: &str,
        token_store: &dyn SecureTokenStore,
        profile_id: &str,
    ) -> Result<Option<RemoteManifestFile>, String> {
        validate_path_segment("profile id", profile_id)?;
        match self
            .get_document(token_store, &profile_path(uid, profile_id))
            .await?
        {
            Some(document) => parse_manifest_document(document, profile_id).map(Some),
            None => Ok(None),
        }
    }

    async fn write_manifest_document(
        &self,
        uid: &str,
        token_store: &dyn SecureTokenStore,
        manifest: &RemoteSyncManifest,
        expected_update_time: Option<&str>,
    ) -> Result<(), FirebaseHttpError> {
        validate_path_segment("profile id", &manifest.profile_id)
            .map_err(FirebaseHttpError::local)?;
        let manifest_json =
            serde_json::to_string(manifest).map_err(|e| FirebaseHttpError::local(e.to_string()))?;
        // The precondition goes through `documents:commit`: it is applied
        // atomically with the write, and (unlike PATCH query parameters) the
        // emulator honours it too.
        let precondition = match expected_update_time {
            Some(update_time) => json!({ "updateTime": update_time }),
            None => json!({ "exists": false }),
        };
        let write = json!({
            "update": {
                "name": self.document_name(&profile_path(uid, &manifest.profile_id)),
                "fields": {
                    MANIFEST_FIELD: { "stringValue": manifest_json },
                    "remote_generation": { "integerValue": manifest.remote_generation.to_string() },
                    "snapshot_id": { "stringValue": manifest.snapshot_id },
                    "updated_at": { "stringValue": manifest.updated_at },
                }
            },
            "currentDocument": precondition,
        });
        self.commit(token_store, vec![write]).await.map(|_| ())
    }

    // ── Chunked objects ─────────────────────────────────────────────────────

    async fn object_metadata(
        &self,
        token_store: &dyn SecureTokenStore,
        path: &str,
    ) -> Result<Option<StoredObject>, String> {
        match self.get_document(token_store, path).await? {
            Some(document) => {
                parse_stored_object(document, path).map(|object| object.complete.then_some(object))
            }
            None => Ok(None),
        }
    }

    async fn upload_object(
        &self,
        token_store: &dyn SecureTokenStore,
        path: &str,
        bytes: &[u8],
        content_type: &str,
    ) -> Result<RemoteObjectMetadata, String> {
        let chunks: Vec<&[u8]> = bytes.chunks(CHUNK_BYTES).collect();
        let sha256 = compute_sha256_hex(bytes);
        let metadata_write = |complete: bool| {
            json!({
                "update": {
                    "name": self.document_name(path),
                    "fields": {
                        "size": { "integerValue": bytes.len().to_string() },
                        "sha256": { "stringValue": sha256 },
                        "chunk_count": { "integerValue": chunks.len().to_string() },
                        "content_type": { "stringValue": content_type },
                        "complete": { "booleanValue": complete },
                    }
                }
            })
        };
        self.commit(token_store, vec![metadata_write(false)])
            .await?;

        let mut index = 0usize;
        for group in chunks.chunks(CHUNKS_PER_COMMIT) {
            let mut writes = Vec::with_capacity(group.len());
            for chunk in group {
                writes.push(json!({
                    "update": {
                        "name": self.document_name(&chunk_path(path, index)),
                        "fields": { "data": { "bytesValue": BASE64.encode(chunk) } },
                    }
                }));
                index += 1;
            }
            self.commit(token_store, writes).await?;
        }

        let commit_time = self.commit(token_store, vec![metadata_write(true)]).await?;
        Ok(object_metadata_for(
            path,
            bytes.len(),
            content_type,
            Some(commit_time).filter(|time| !time.is_empty()),
        ))
    }

    async fn download_object(
        &self,
        token_store: &dyn SecureTokenStore,
        path: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let object = self
            .object_metadata(token_store, path)
            .await?
            .ok_or_else(|| format!("'{path}' was not found in the cloud"))?;
        if object.size > max_bytes {
            return Err(format!(
                "'{path}' is {} bytes, over the {max_bytes} byte limit",
                object.size
            ));
        }

        let mut bytes = Vec::with_capacity(object.size);
        let url = format!("{}:batchGet", self.documents_root());
        let indices: Vec<usize> = (0..object.chunk_count).collect();
        for group in indices.chunks(CHUNKS_PER_READ) {
            let names: Vec<String> = group
                .iter()
                .map(|index| self.document_name(&chunk_path(path, *index)))
                .collect();
            let entries: Vec<BatchGetEntry> = self
                .send_json(
                    Method::POST,
                    &url,
                    token_store,
                    Some(&json!({ "documents": names })),
                )
                .await
                .map_err(String::from)?;
            let mut found = BTreeMap::new();
            for entry in entries {
                if let Some(missing) = entry.missing {
                    return Err(format!("'{path}' is incomplete in the cloud ({missing})"));
                }
                if let Some(document) = entry.found {
                    found.insert(document.name.clone(), decode_chunk(&document)?);
                }
            }
            for name in &names {
                let chunk = found
                    .remove(name)
                    .ok_or_else(|| format!("'{path}' is incomplete in the cloud"))?;
                if bytes.len() + chunk.len() > object.size {
                    return Err(format!("'{path}' is larger than its recorded size"));
                }
                bytes.extend_from_slice(&chunk);
            }
        }

        if bytes.len() != object.size {
            return Err(format!("'{path}' is incomplete in the cloud"));
        }
        let actual = compute_sha256_hex(&bytes);
        if actual != object.sha256 {
            return Err(format!(
                "'{path}' failed its integrity check (expected {}, got {actual})",
                object.sha256
            ));
        }
        Ok(bytes)
    }

    /// Deletes an object's metadata document and all of its chunks, including
    /// leftovers from an interrupted upload.
    async fn delete_object(
        &self,
        token_store: &dyn SecureTokenStore,
        path: &str,
    ) -> Result<(), String> {
        let mut paths: Vec<String> = self
            .list_collection(token_store, &format!("{path}/chunks"), true)
            .await?
            .iter()
            .map(|document| self.relative_path(&document.name).to_string())
            .collect();
        // Metadata last, mirroring the upload order.
        paths.push(path.to_string());
        self.delete_documents(token_store, &paths).await
    }

    /// Keeps the newest [`SNAPSHOTS_TO_KEEP`] snapshots of a profile plus any
    /// in `keep`, and deletes the rest. Best effort: storage is only reclaimed.
    async fn prune_snapshots(
        &self,
        uid: &str,
        token_store: &dyn SecureTokenStore,
        profile_id: &str,
        keep: &[&str],
    ) {
        let collection = snapshots_collection(uid);
        let prefix = format!("{profile_id}.");
        let Ok(documents) = self.list_collection(token_store, &collection, true).await else {
            return;
        };
        let snapshots: Vec<(String, String)> = documents
            .iter()
            .filter_map(|document| {
                let snapshot_id = document_id(&document.name).strip_prefix(&prefix)?;
                Some((
                    snapshot_id.to_string(),
                    document.update_time.clone().unwrap_or_default(),
                ))
            })
            .collect();
        for snapshot_id in snapshots_to_prune(snapshots, keep, SNAPSHOTS_TO_KEEP) {
            let _ = self
                .delete_object(token_store, &format!("{collection}/{prefix}{snapshot_id}"))
                .await;
        }
    }

    // ── Operations used by the sync engine ─────────────────────────────────

    async fn list_profiles_impl(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<Vec<RemoteManifestFile>, String> {
        let (_, uid) = self.credentials(token_store).await?;
        let documents = self
            .list_collection(token_store, &profiles_collection(&uid), false)
            .await?;
        collect_profile_manifests(documents)
    }

    async fn read_manifest_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        profile_id: &str,
    ) -> Result<Option<RemoteManifestFile>, String> {
        let (_, uid) = self.credentials(token_store).await?;
        let manifest = self
            .get_manifest_document(&uid, token_store, profile_id)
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
        let (_, uid) = self.credentials(token_store).await?;
        let profile_id = manifest.profile_id.as_str();
        let existing = self
            .get_manifest_document(&uid, token_store, profile_id)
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
            .write_manifest_document(&uid, token_store, manifest, expected_update_time)
            .await
        {
            if !error.is_precondition_failure() {
                return Err(error.into());
            }
        }

        let confirmed = self
            .get_manifest_document(&uid, token_store, profile_id)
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
        let (_, uid) = self.credentials(token_store).await?;
        let path = snapshot_path(&uid, profile_id, &snapshot.snapshot_id)?;
        let archive = archive_snapshot(snapshot)?;
        // Snapshots are immutable and named by id: an existing object is this one.
        let file = match self.object_metadata(token_store, &path).await? {
            Some(existing) => existing.metadata,
            None => {
                self.upload_object(
                    token_store,
                    &path,
                    &archive.gzipped_bytes,
                    SNAPSHOT_CONTENT_TYPE,
                )
                .await?
            }
        };

        // Never prune the snapshot the manifest currently points at: other
        // devices may still be downloading it.
        let current = self
            .get_manifest_document(&uid, token_store, profile_id)
            .await
            .ok()
            .flatten()
            .map(|manifest| manifest.manifest.snapshot_id);
        let mut keep = vec![snapshot.snapshot_id.as_str()];
        if let Some(current) = current.as_deref() {
            keep.push(current);
        }
        self.prune_snapshots(&uid, token_store, profile_id, &keep)
            .await;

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
        let (_, uid) = self.credentials(token_store).await?;
        let path = snapshot_path(&uid, profile_id, snapshot_id)?;
        let bytes = self
            .download_object(token_store, &path, MAX_SNAPSHOT_ARCHIVE_BYTES)
            .await
            .map_err(|e| format!("Failed to download snapshot '{snapshot_id}': {e}"))?;
        parse_archived_snapshot(&bytes, expected_sha256)
    }

    async fn list_blob_files_impl(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<BTreeMap<String, RemoteObjectMetadata>, String> {
        let (_, uid) = self.credentials(token_store).await?;
        let mut files = BTreeMap::new();
        for document in self
            .list_collection(token_store, &blobs_collection(&uid), false)
            .await?
        {
            let path = self.relative_path(&document.name).to_string();
            let hash = document_id(&path).to_string();
            if !is_sha256_hex(&hash) {
                continue;
            }
            // Blobs are content-addressed: an unreadable one is treated as
            // missing, so the next upload rewrites it instead of every cover
            // upload failing on it.
            match parse_stored_object(document, &path) {
                Ok(object) if object.complete => {
                    files.insert(hash, object.metadata);
                }
                Ok(_) => {}
                Err(error) => eprintln!("[sync] ignoring unreadable cover blob {hash}: {error}"),
            }
        }
        Ok(files)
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
        let (_, uid) = self.credentials(token_store).await?;
        let path = format!("{}/{sha256}", blobs_collection(&uid));
        if check_existing {
            if let Some(document) = self.get_document(token_store, &path).await? {
                // An unreadable leftover is overwritten below, as in list_blob_files.
                if let Ok(existing) = parse_stored_object(document, &path) {
                    if existing.complete {
                        return Ok(existing.metadata);
                    }
                }
            }
        }
        self.upload_object(token_store, &path, bytes, BLOB_CONTENT_TYPE)
            .await
    }

    async fn download_blob_by_id_impl(
        &self,
        token_store: &dyn SecureTokenStore,
        object_id: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        let (_, uid) = self.credentials(token_store).await?;
        let hash = object_id
            .strip_prefix(&format!("{}/", blobs_collection(&uid)))
            .filter(|hash| is_sha256_hex(hash))
            .ok_or_else(|| format!("'{object_id}' is not one of this account's cover blobs"))?;
        let bytes = self
            .download_object(
                token_store,
                object_id,
                max_bytes.min(MAX_SYNC_COVER_BLOB_BYTES),
            )
            .await?;
        // Content-addressed: the name must match the content too.
        if compute_sha256_hex(&bytes) != hash {
            return Err(format!("Cover blob '{hash}' failed its integrity check"));
        }
        Ok(bytes)
    }

    /// Removes every document that belongs to the signed-in account: manifests,
    /// snapshots and cover blobs. Run before deleting the account itself.
    pub async fn delete_all_account_data(
        &self,
        token_store: &dyn SecureTokenStore,
    ) -> Result<(), String> {
        let (_, uid) = self.credentials(token_store).await?;
        // Manifests go first, so an interrupted deletion never leaves another
        // device a manifest whose snapshot is already gone.
        let profiles: Vec<String> = self
            .list_collection(token_store, &profiles_collection(&uid), true)
            .await?
            .iter()
            .map(|profile| self.relative_path(&profile.name).to_string())
            .collect();
        self.delete_documents(token_store, &profiles).await?;
        for collection in [snapshots_collection(&uid), blobs_collection(&uid)] {
            for object in self.list_collection(token_store, &collection, true).await? {
                let object_path = self.relative_path(&object.name).to_string();
                self.delete_object(token_store, &object_path).await?;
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

fn collect_profile_manifests(
    documents: Vec<FirestoreDocument>,
) -> Result<Vec<RemoteManifestFile>, String> {
    let mut manifests = Vec::new();
    for document in documents {
        let profile_id = document_id(&document.name).to_string();
        // Skip unreadable/corrupt profile documents so one broken entry cannot
        // hide valid profiles, while still surfacing valid manifests from a
        // newer app/schema version.
        let manifest = match parse_manifest_document(document, &profile_id) {
            Ok(manifest) => manifest,
            Err(error) => {
                eprintln!("[sync] ignoring unreadable cloud profile {profile_id}: {error}");
                continue;
            }
        };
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

fn integer_field(document: &FirestoreDocument, field: &str) -> Option<usize> {
    let value = document.fields.get(field)?.get("integerValue")?;
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number.as_u64().and_then(|n| usize::try_from(n).ok()),
        _ => None,
    }
}

fn string_field<'d>(document: &'d FirestoreDocument, field: &str) -> Option<&'d str> {
    document.fields.get(field)?.get("stringValue")?.as_str()
}

/// Reads a chunked object's metadata document. `path` (`users/…`) becomes the
/// object id, so a blob's id is `users/{uid}/blobs/{sha256}`.
fn parse_stored_object(document: FirestoreDocument, path: &str) -> Result<StoredObject, String> {
    let malformed = || format!("The cloud object '{path}' is malformed");
    let size = integer_field(&document, "size").ok_or_else(malformed)?;
    let chunk_count = integer_field(&document, "chunk_count").ok_or_else(malformed)?;
    let sha256 = string_field(&document, "sha256")
        .filter(|hash| is_sha256_hex(hash))
        .ok_or_else(malformed)?
        .to_string();
    if chunk_count != size.div_ceil(CHUNK_BYTES) {
        return Err(malformed());
    }
    let content_type = string_field(&document, "content_type").unwrap_or(BLOB_CONTENT_TYPE);
    let complete = document
        .fields
        .get("complete")
        .and_then(|value| value.get("booleanValue"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(StoredObject {
        metadata: object_metadata_for(path, size, content_type, document.update_time.clone()),
        size,
        sha256,
        chunk_count,
        complete,
    })
}

fn object_metadata_for(
    path: &str,
    size: usize,
    content_type: &str,
    modified_time: Option<String>,
) -> RemoteObjectMetadata {
    RemoteObjectMetadata {
        id: path.to_string(),
        name: document_id(path).to_string(),
        mime_type: Some(content_type.to_string()),
        size: Some(size.to_string()),
        modified_time,
    }
}

fn decode_chunk(document: &FirestoreDocument) -> Result<Vec<u8>, String> {
    let encoded = document
        .fields
        .get("data")
        .and_then(|value| value.get("bytesValue"))
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Cloud chunk '{}' is malformed", document.name))?;
    BASE64
        .decode(encoded)
        .map_err(|e| format!("Cloud chunk '{}' is malformed: {e}", document.name))
}

/// Snapshot ids to delete: everything except the `keep_newest` most recently
/// written and the ids in `keep`.
fn snapshots_to_prune(
    mut snapshots: Vec<(String, String)>,
    keep: &[&str],
    keep_newest: usize,
) -> Vec<String> {
    // RFC 3339 times from Firestore sort lexicographically; newest first.
    snapshots.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    snapshots
        .into_iter()
        .skip(keep_newest)
        .map(|(id, _)| id)
        .filter(|id| !keep.contains(&id.as_str()))
        .collect()
}

fn document_id(document_name: &str) -> &str {
    document_name.rsplit('/').next().unwrap_or(document_name)
}

fn profiles_collection(uid: &str) -> String {
    format!("users/{uid}/profiles")
}

fn profile_path(uid: &str, profile_id: &str) -> String {
    format!("{}/{profile_id}", profiles_collection(uid))
}

fn blobs_collection(uid: &str) -> String {
    format!("users/{uid}/blobs")
}

fn snapshots_collection(uid: &str) -> String {
    format!("users/{uid}/snapshots")
}

/// `.` never occurs in validated ids, so `{profileId}.{snapshotId}` is unambiguous.
fn snapshot_path(uid: &str, profile_id: &str, snapshot_id: &str) -> Result<String, String> {
    validate_path_segment("profile id", profile_id)?;
    validate_path_segment("snapshot id", snapshot_id)?;
    Ok(format!(
        "{}/{profile_id}.{snapshot_id}",
        snapshots_collection(uid)
    ))
}

fn chunk_path(object_path: &str, index: usize) -> String {
    format!("{object_path}/chunks/{index:05}")
}

/// Ids become Firestore path segments, so keep them to a safe character set
/// (sync ids are generated as `prof_…`/`snap_…` with UUIDs).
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

    fn meta_document(fields: Value) -> FirestoreDocument {
        FirestoreDocument {
            name: "projects/p/databases/(default)/documents/users/u/blobs/x".to_string(),
            fields: serde_json::from_value(fields).unwrap(),
            update_time: Some("2026-01-01T00:00:00Z".to_string()),
        }
    }

    #[test]
    fn path_segments_reject_traversal_and_separators() {
        assert!(validate_path_segment("id", "prof_123-abc").is_ok());
        assert!(validate_path_segment("id", "../other").is_err());
        assert!(validate_path_segment("id", "a/b").is_err());
        assert!(validate_path_segment("id", "").is_err());
        assert!(snapshot_path("u", "prof_1", "snap/../../x").is_err());
        assert_eq!(
            snapshot_path("u", "prof_1", "snap_1").unwrap(),
            "users/u/snapshots/prof_1.snap_1"
        );
        assert_eq!(
            chunk_path("users/u/blobs/h", 7),
            "users/u/blobs/h/chunks/00007"
        );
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
    fn profile_listing_skips_corrupt_documents_and_keeps_valid_ones() {
        let manifest_b = RemoteSyncManifest::new("prof_b", "Beta", "snap_b", "bb", 1, "t1", "dev");
        let manifest_a = RemoteSyncManifest::new("prof_a", "Alpha", "snap_a", "aa", 2, "t2", "dev");
        let valid_doc = |id: &str, manifest: &RemoteSyncManifest| FirestoreDocument {
            name: format!("projects/p/databases/(default)/documents/users/u/profiles/{id}"),
            fields: BTreeMap::from([(
                MANIFEST_FIELD.to_string(),
                json!({ "stringValue": serde_json::to_string(manifest).unwrap() }),
            )]),
            update_time: Some("2026-01-01T00:00:00Z".to_string()),
        };
        let corrupt_empty = FirestoreDocument {
            name: "projects/p/databases/(default)/documents/users/u/profiles/prof_empty".to_string(),
            fields: BTreeMap::new(),
            update_time: Some("2026-01-01T00:00:00Z".to_string()),
        };
        let corrupt_json = FirestoreDocument {
            name: "projects/p/databases/(default)/documents/users/u/profiles/prof_bad_json"
                .to_string(),
            fields: BTreeMap::from([(MANIFEST_FIELD.to_string(), json!({ "stringValue": "{bad" }))]),
            update_time: Some("2026-01-01T00:00:00Z".to_string()),
        };
        let mismatched_id = valid_doc("prof_wrong_key", &manifest_a);

        let listed = collect_profile_manifests(vec![
            valid_doc("prof_b", &manifest_b),
            corrupt_empty,
            corrupt_json,
            mismatched_id,
            valid_doc("prof_a", &manifest_a),
        ])
        .unwrap();

        let ids: Vec<&str> = listed.iter().map(|m| m.manifest.profile_id.as_str()).collect();
        assert_eq!(ids, vec!["prof_a", "prof_b"]);
    }

    #[test]
    fn profile_listing_still_surfaces_valid_newer_schema_profiles() {
        let current = RemoteSyncManifest::new("prof_ok", "Current", "snap_1", "aa", 1, "t1", "dev");
        let mut newer =
            RemoteSyncManifest::new("prof_future", "Future", "snap_2", "bb", 1, "t2", "dev");
        newer.db_schema_version = crate::db::CURRENT_SCHEMA_VERSION + 1;
        let doc = |id: &str, manifest: &RemoteSyncManifest| FirestoreDocument {
            name: format!("projects/p/databases/(default)/documents/users/u/profiles/{id}"),
            fields: BTreeMap::from([(
                MANIFEST_FIELD.to_string(),
                json!({ "stringValue": serde_json::to_string(manifest).unwrap() }),
            )]),
            update_time: Some("2026-01-01T00:00:00Z".to_string()),
        };

        let error = collect_profile_manifests(vec![
            doc("prof_ok", &current),
            doc("prof_future", &newer),
        ])
        .unwrap_err();
        assert!(error.contains("unsupported DB schema version"), "{error}");
    }

    #[test]
    fn stored_objects_keep_the_full_path_as_id() {
        let hash = compute_sha256_hex(b"twelve bytes");
        let object = parse_stored_object(
            meta_document(json!({
                "size": { "integerValue": "12" },
                "chunk_count": { "integerValue": "1" },
                "sha256": { "stringValue": hash },
                "content_type": { "stringValue": BLOB_CONTENT_TYPE },
                "complete": { "booleanValue": true },
            })),
            "users/u/blobs/abc",
        )
        .unwrap();
        assert_eq!(object.metadata.id, "users/u/blobs/abc");
        assert_eq!(object.metadata.name, "abc");
        assert_eq!(object.metadata.size.as_deref(), Some("12"));
        assert_eq!(object.chunk_count, 1);
        assert_eq!(object.sha256, hash);
        assert!(object.complete);
    }

    #[test]
    fn stored_objects_with_inconsistent_chunk_counts_are_rejected() {
        let hash = compute_sha256_hex(b"x");
        let document = |size: usize, chunks: usize| {
            meta_document(json!({
                "size": { "integerValue": size.to_string() },
                "chunk_count": { "integerValue": chunks.to_string() },
                "sha256": { "stringValue": hash },
            }))
        };
        assert!(parse_stored_object(document(CHUNK_BYTES + 1, 2), "p").is_ok());
        assert!(parse_stored_object(document(0, 0), "p").is_ok());
        assert!(parse_stored_object(document(CHUNK_BYTES + 1, 1), "p").is_err());
        assert!(parse_stored_object(document(10, 3), "p").is_err());
        assert!(parse_stored_object(meta_document(json!({})), "p").is_err());
    }

    #[test]
    fn chunks_decode_from_base64() {
        let document = meta_document(json!({ "data": { "bytesValue": BASE64.encode(b"hi") } }));
        assert_eq!(decode_chunk(&document).unwrap(), b"hi");
        let broken = meta_document(json!({ "data": { "bytesValue": "!!" } }));
        assert!(decode_chunk(&broken).is_err());
    }

    #[test]
    fn pruning_keeps_the_newest_and_the_pinned_snapshots() {
        let snapshots = vec![
            ("snap_a".to_string(), "2026-01-01T00:00:01Z".to_string()),
            ("snap_b".to_string(), "2026-01-01T00:00:05Z".to_string()),
            ("snap_c".to_string(), "2026-01-01T00:00:03Z".to_string()),
            ("snap_d".to_string(), "2026-01-01T00:00:04Z".to_string()),
            ("snap_e".to_string(), "2026-01-01T00:00:02Z".to_string()),
        ];
        // Newest three are b, d, c; a is pinned (the manifest still points at it).
        assert_eq!(
            snapshots_to_prune(snapshots.clone(), &["snap_a"], 3),
            vec!["snap_e".to_string()]
        );
        assert!(snapshots_to_prune(snapshots[..2].to_vec(), &[], 3).is_empty());
    }

    #[tokio::test]
    async fn firestore_401_refreshes_cached_id_token_and_retries_once() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        use axum::{
            http::{HeaderMap, StatusCode as AxumStatus},
            routing::{get, post},
            Json, Router,
        };

        use crate::sync_auth::tests::MemoryTokenStore;

        let firestore_calls = Arc::new(AtomicUsize::new(0));
        let token_calls = Arc::new(AtomicUsize::new(0));
        let firestore_calls_handler = Arc::clone(&firestore_calls);
        let token_calls_handler = Arc::clone(&token_calls);

        let manifest = RemoteSyncManifest::new("prof_1", "Me", "snap_1", "aa", 1, "t1", "dev");
        let manifest_json = serde_json::to_string(&manifest).unwrap();

        let app = Router::new()
            .route(
                "/token",
                post(move || {
                    let token_calls = Arc::clone(&token_calls_handler);
                    async move {
                        token_calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "id_token": "fresh-id-token",
                            "refresh_token": "refresh",
                            "expires_in": "3600",
                            "user_id": "uid-1"
                        }))
                    }
                }),
            )
            .route(
                "/v1/projects/demo/databases/(default)/documents/users/uid-1/profiles/prof_1",
                get(move |headers: HeaderMap| {
                    let firestore_calls = Arc::clone(&firestore_calls_handler);
                    let manifest_json = manifest_json.clone();
                    async move {
                        firestore_calls.fetch_add(1, Ordering::SeqCst);
                        let auth = headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok());
                        if auth == Some("Bearer fresh-id-token") {
                            (
                                AxumStatus::OK,
                                Json(json!({
                                    "name": "projects/demo/databases/(default)/documents/users/uid-1/profiles/prof_1",
                                    "fields": {
                                        MANIFEST_FIELD: { "stringValue": manifest_json }
                                    },
                                    "updateTime": "2026-01-01T00:00:00Z"
                                })),
                            )
                        } else {
                            (
                                AxumStatus::UNAUTHORIZED,
                                Json(json!({
                                    "error": { "status": "UNAUTHENTICATED", "message": "Invalid token" }
                                })),
                            )
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = FirebaseConfig::new("key", "demo");
        config.token_base_url = format!("http://{addr}");
        config.firestore_base_url = format!("http://{addr}/v1");

        let client = FirebaseSyncClient::new(config).unwrap();
        let store = MemoryTokenStore::signed_in("uid-1", "a@example.com");

        let result = client.read_manifest(&store, "prof_1").await.unwrap().unwrap();
        assert_eq!(result.manifest.profile_id, "prof_1");
        assert_eq!(firestore_calls.load(Ordering::SeqCst), 2);
        assert_eq!(token_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.load_session().unwrap().unwrap().id_token.as_deref(),
            Some("fresh-id-token")
        );

        server.abort();
    }

    #[tokio::test]
    async fn firestore_403_does_not_refresh_or_retry() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        use axum::{
            http::StatusCode as AxumStatus,
            routing::{get, post},
            Json, Router,
        };

        use crate::sync_auth::tests::MemoryTokenStore;

        let firestore_calls = Arc::new(AtomicUsize::new(0));
        let token_calls = Arc::new(AtomicUsize::new(0));
        let firestore_calls_handler = Arc::clone(&firestore_calls);
        let token_calls_handler = Arc::clone(&token_calls);

        let app = Router::new()
            .route(
                "/token",
                post(move || {
                    let token_calls = Arc::clone(&token_calls_handler);
                    async move {
                        token_calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "id_token": "should-not-be-used",
                            "refresh_token": "refresh",
                            "expires_in": "3600",
                            "user_id": "uid-1"
                        }))
                    }
                }),
            )
            .route(
                "/v1/projects/demo/databases/(default)/documents/users/uid-1/profiles/prof_1",
                get(move || {
                    let firestore_calls = Arc::clone(&firestore_calls_handler);
                    async move {
                        firestore_calls.fetch_add(1, Ordering::SeqCst);
                        (
                            AxumStatus::FORBIDDEN,
                            Json(json!({
                                "error": { "status": "PERMISSION_DENIED", "message": "Denied by rules" }
                            })),
                        )
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = FirebaseConfig::new("key", "demo");
        config.token_base_url = format!("http://{addr}");
        config.firestore_base_url = format!("http://{addr}/v1");

        let client = FirebaseSyncClient::new(config).unwrap();
        let store = MemoryTokenStore::signed_in("uid-1", "a@example.com");

        let error = client.read_manifest(&store, "prof_1").await.unwrap_err();
        assert!(error.contains("403"), "{error}");
        assert_eq!(firestore_calls.load(Ordering::SeqCst), 1);
        assert_eq!(token_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            store.load_session().unwrap().unwrap().id_token.as_deref(),
            Some("id-token")
        );

        server.abort();
    }
}

/// End-to-end checks against the Firebase Emulator Suite. Skipped unless
/// `FIREBASE_EMULATOR=1`; start the emulators first:
///
/// ```text
/// firebase emulators:start --project demo-kechimochi --only auth,firestore
/// FIREBASE_EMULATOR=1 FIREBASE_AUTH_EMULATOR_HOST=127.0.0.1:9099 \
///   FIRESTORE_EMULATOR_HOST=127.0.0.1:8080 cargo test firebase_emulator -- --nocapture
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

    /// Titles with their total logged minutes, sorted: two devices hold the same
    /// library when these are equal.
    fn library(conn: &Arc<Mutex<Connection>>) -> Vec<(String, i64)> {
        let conn = conn.lock().unwrap();
        let mut entries: Vec<(String, i64)> = db::get_all_media(&conn)
            .unwrap()
            .into_iter()
            .map(|media| {
                let minutes = db::get_logs_for_media(&conn, media.id.unwrap())
                    .unwrap()
                    .iter()
                    .map(|log| log.duration_minutes)
                    .sum();
                (media.title, minutes)
            })
            .collect();
        entries.sort();
        entries
    }

    fn description(conn: &Arc<Mutex<Connection>>, title: &str) -> String {
        db::get_all_media(&conn.lock().unwrap())
            .unwrap()
            .into_iter()
            .find(|media| media.title == title)
            .unwrap()
            .description
    }

    fn set_description(conn: &Arc<Mutex<Connection>>, title: &str, text: &str) {
        let conn_guard = conn.lock().unwrap();
        let mut media = db::get_all_media(&conn_guard)
            .unwrap()
            .into_iter()
            .find(|media| media.title == title)
            .unwrap();
        media.description = text.to_string();
        db::update_media(&conn_guard, &media).unwrap();
    }

    #[tokio::test]
    async fn firebase_emulator_three_devices_converge_after_concurrent_edits_and_deletes() {
        let Some(config) = emulator_config() else {
            return;
        };
        // Each device keeps its own session, as separate installs would.
        let email = unique_email("converge");
        let password = "correct horse battery";
        let session_a = MemoryTokenStore::default();
        sync_auth::sign_up(&config, &session_a, &email, password)
            .await
            .unwrap();
        let session_b = MemoryTokenStore::default();
        sync_auth::sign_in(&config, &session_b, &email, password)
            .await
            .unwrap();

        let (dir_a, conn_a) = device();
        add_media_with_log(&conn_a, "Shared", 30);
        sync_orchestrator::create_remote_sync_profile(
            dir_a.path(),
            &conn_a,
            &config,
            &session_a,
            None,
        )
        .await
        .unwrap();
        let profile_id = sync_orchestrator::list_remote_sync_profiles(&config, &session_b)
            .await
            .unwrap()[0]
            .profile_id
            .clone();
        let (dir_b, conn_b) = device();
        sync_orchestrator::attach_remote_sync_profile(
            dir_b.path(),
            &conn_b,
            &config,
            &session_b,
            &profile_id,
            None,
        )
        .await
        .unwrap();

        // Both devices edit while offline from each other: new media on each,
        // a log on the shared media from B, and a description on it from A.
        add_media_with_log(&conn_a, "Only on A", 10);
        set_description(&conn_a, "Shared", "edited on A");
        add_media_with_log(&conn_b, "Only on B", 20);
        {
            let id = media_id(&conn_b, "Shared");
            add_log(&conn_b.lock().unwrap(), id, 5);
        }
        mark_dirty(dir_a.path());
        mark_dirty(dir_b.path());

        // Sync both at the same moment, so their manifest writes race.
        let (result_a, result_b) = tokio::join!(
            sync_orchestrator::run_sync(dir_a.path(), &conn_a, &config, &session_a),
            sync_orchestrator::run_sync(dir_b.path(), &conn_b, &config, &session_b),
        );
        let (result_a, result_b) = (result_a.unwrap(), result_b.unwrap());
        eprintln!(
            "race: a.lost_race={} b.lost_race={}",
            result_a.lost_race, result_b.lost_race
        );
        // Settle: whoever lost the race publishes now, then the other pulls.
        for _ in 0..2 {
            for (dir, conn, session) in [
                (dir_a.path(), &conn_a, &session_a),
                (dir_b.path(), &conn_b, &session_b),
            ] {
                let result = sync_orchestrator::run_sync(dir, conn, &config, session)
                    .await
                    .unwrap();
                assert_eq!(result.sync_status.conflict_count, 0, "unexpected conflicts");
            }
        }

        let expected = vec![
            ("Only on A".to_string(), 10),
            ("Only on B".to_string(), 20),
            ("Shared".to_string(), 35),
        ];
        assert_eq!(library(&conn_a), expected);
        assert_eq!(library(&conn_b), expected);
        assert_eq!(description(&conn_b, "Shared"), "edited on A");

        // A deletion on B reaches A.
        {
            let id = media_id(&conn_b, "Only on A");
            db::delete_media(&conn_b.lock().unwrap(), id).unwrap();
        }
        mark_dirty(dir_b.path());
        sync_orchestrator::run_sync(dir_b.path(), &conn_b, &config, &session_b)
            .await
            .unwrap();
        sync_orchestrator::run_sync(dir_a.path(), &conn_a, &config, &session_a)
            .await
            .unwrap();
        let after_delete = vec![("Only on B".to_string(), 20), ("Shared".to_string(), 35)];
        assert_eq!(library(&conn_a), after_delete);

        // A brand-new third device gets exactly the converged library.
        let session_c = MemoryTokenStore::default();
        sync_auth::sign_in(&config, &session_c, &email, password)
            .await
            .unwrap();
        let (dir_c, conn_c) = device();
        sync_orchestrator::attach_remote_sync_profile(
            dir_c.path(),
            &conn_c,
            &config,
            &session_c,
            &profile_id,
            None,
        )
        .await
        .unwrap();
        assert_eq!(library(&conn_c), after_delete);
        assert_eq!(description(&conn_c, "Shared"), "edited on A");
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
        let rival = RemoteSyncManifest::new("prof_cas", "P", "snap_y", "dd", 2, "t4", "dev_b");
        let error = client
            .write_manifest_document(&uid, &session, &rival, Some(&stale.etag))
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

        // A cover bigger than one chunk is split and reassembled.
        let large: Vec<u8> = (0..(2 * CHUNK_BYTES + 12_345))
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let large_hash = compute_sha256_hex(&large);
        let uploaded = client
            .upload_blob_known_missing(&session, &large_hash, &large)
            .await
            .unwrap();
        assert_eq!(
            uploaded.size.as_deref(),
            Some(large.len().to_string().as_str())
        );
        let large_back = client
            .download_blob_by_id(&session, &uploaded.id, MAX_SYNC_COVER_BLOB_BYTES)
            .await
            .unwrap();
        assert_eq!(large_back, large);
        assert_eq!(client.list_blob_files(&session).await.unwrap().len(), 2);

        // An upload interrupted after its first chunk stays invisible to sync...
        let (_, uid) = client.credentials(&session).await.unwrap();
        let leftover_hash = compute_sha256_hex(b"interrupted");
        let leftover = format!("{}/{leftover_hash}", blobs_collection(&uid));
        client
            .commit(
                &session,
                vec![
                    json!({ "update": {
                        "name": client.document_name(&leftover),
                        "fields": {
                            "size": { "integerValue": "11" },
                            "sha256": { "stringValue": leftover_hash },
                            "chunk_count": { "integerValue": "1" },
                            "complete": { "booleanValue": false },
                        }
                    }}),
                    json!({ "update": {
                        "name": client.document_name(&chunk_path(&leftover, 0)),
                        "fields": { "data": { "bytesValue": BASE64.encode(b"interrupted") } }
                    }}),
                ],
            )
            .await
            .unwrap();
        assert_eq!(client.list_blob_files(&session).await.unwrap().len(), 2);
        assert!(client
            .download_blob_by_id(&session, &leftover, MAX_SYNC_COVER_BLOB_BYTES)
            .await
            .is_err());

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
        // ...and account deletion still removes its chunks.
        assert!(client
            .get_document(&session, &chunk_path(&leftover, 0))
            .await
            .unwrap()
            .is_none());
        assert!(client.list_blob_files(&session).await.unwrap().is_empty());
        assert!(client
            .list_remote_sync_profiles(&session)
            .await
            .unwrap()
            .is_empty());
        let fresh = sync_auth::reauthenticate(&config, &session, "correct horse battery")
            .await
            .unwrap();
        sync_auth::delete_account(&config, &session, &fresh)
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
