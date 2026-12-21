//! Backend-neutral pieces of cloud sync: the manifest/snapshot/blob types the
//! sync engine works with, snapshot archiving and validation, and the
//! `RemoteSyncStore` trait that a storage backend implements.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{Read, Write};

use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::db;
use crate::sync_auth::SecureTokenStore;
use crate::sync_snapshot::{self, SyncSnapshot, SYNC_PROTOCOL_VERSION};

pub(crate) const MAX_SNAPSHOT_JSON_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_SYNC_COVER_BLOB_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteObjectMetadata {
    pub id: String,
    pub name: String,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub size: Option<String>,
    #[serde(default, rename = "modifiedTime")]
    pub modified_time: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemoteSyncManifest {
    pub sync_protocol_version: i64,
    pub db_schema_version: i64,
    pub profile_id: String,
    pub profile_name: String,
    pub snapshot_id: String,
    pub snapshot_sha256: String,
    pub remote_generation: i64,
    pub updated_at: String,
    pub last_writer_device_id: String,
}

impl RemoteSyncManifest {
    pub fn new(
        profile_id: &str,
        profile_name: &str,
        snapshot_id: &str,
        snapshot_sha256: &str,
        remote_generation: i64,
        updated_at: &str,
        last_writer_device_id: &str,
    ) -> Self {
        Self {
            sync_protocol_version: SYNC_PROTOCOL_VERSION,
            db_schema_version: db::CURRENT_SCHEMA_VERSION,
            profile_id: profile_id.to_string(),
            profile_name: profile_name.to_string(),
            snapshot_id: snapshot_id.to_string(),
            snapshot_sha256: snapshot_sha256.to_string(),
            remote_generation,
            updated_at: updated_at.to_string(),
            last_writer_device_id: last_writer_device_id.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteManifestFile {
    pub file: RemoteObjectMetadata,
    pub manifest: RemoteSyncManifest,
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedSnapshot {
    pub file: RemoteObjectMetadata,
    pub snapshot_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestWriteOutcome {
    pub file: RemoteObjectMetadata,
    pub written_manifest: RemoteSyncManifest,
    pub confirmed_manifest: RemoteSyncManifest,
    pub race_won: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotArchive {
    pub canonical_json: String,
    pub sha256: String,
    pub gzipped_bytes: Vec<u8>,
}

/// Stable display/state name for a profile's remote manifest. The format is
/// kept from the Drive backend so persisted sync state stays comparable.
pub fn manifest_file_name(profile_id: &str) -> String {
    format!("kechimochi-manifest-{profile_id}.json")
}

/// A cloud storage backend for sync. Every method takes the token store so the
/// backend can obtain (and refresh) credentials for the signed-in account.
pub trait RemoteSyncStore: Clone + Send + Sync + 'static {
    fn list_remote_sync_profiles<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
    ) -> impl Future<Output = Result<Vec<RemoteManifestFile>, String>> + Send + 'a;

    fn read_manifest<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        profile_id: &'a str,
    ) -> impl Future<Output = Result<Option<RemoteManifestFile>, String>> + Send + 'a;

    /// Compare-and-swap write of a profile manifest. The write only wins when
    /// `manifest.remote_generation` is exactly one past the stored generation
    /// (or 1 when no manifest exists yet) and nobody else wrote in between.
    fn upsert_manifest_and_confirm<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        manifest: &'a RemoteSyncManifest,
    ) -> impl Future<Output = Result<ManifestWriteOutcome, String>> + Send + 'a;

    fn upload_snapshot<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        profile_id: &'a str,
        snapshot: &'a SyncSnapshot,
    ) -> impl Future<Output = Result<UploadedSnapshot, String>> + Send + 'a;

    fn download_snapshot<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        profile_id: &'a str,
        snapshot_id: &'a str,
        expected_sha256: &'a str,
    ) -> impl Future<Output = Result<SyncSnapshot, String>> + Send + 'a;

    fn list_blob_hashes<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
    ) -> impl Future<Output = Result<BTreeSet<String>, String>> + Send + 'a;

    /// Remote cover blobs keyed by sha256; the metadata `id` is what
    /// `download_blob_by_id` takes.
    fn list_blob_files<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
    ) -> impl Future<Output = Result<BTreeMap<String, RemoteObjectMetadata>, String>> + Send + 'a;

    fn upload_blob<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        sha256: &'a str,
        bytes: &'a [u8],
    ) -> impl Future<Output = Result<RemoteObjectMetadata, String>> + Send + 'a;

    /// Upload a blob the caller has just seen missing from `list_blob_hashes`,
    /// skipping the existence check.
    fn upload_blob_known_missing<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        sha256: &'a str,
        bytes: &'a [u8],
    ) -> impl Future<Output = Result<RemoteObjectMetadata, String>> + Send + 'a;

    fn download_blob_by_id<'a>(
        &'a self,
        token_store: &'a dyn SecureTokenStore,
        object_id: &'a str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<Vec<u8>, String>> + Send + 'a;
}

pub fn archive_snapshot(snapshot: &SyncSnapshot) -> Result<SnapshotArchive, String> {
    let canonical_json = sync_snapshot::snapshot_to_canonical_json(snapshot)?;
    let sha256 = compute_sha256_hex(canonical_json.as_bytes());

    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(canonical_json.as_bytes())
        .map_err(|e| e.to_string())?;
    let gzipped_bytes = encoder.finish().map_err(|e| e.to_string())?;

    Ok(SnapshotArchive {
        canonical_json,
        sha256,
        gzipped_bytes,
    })
}

pub fn parse_archived_snapshot(
    gzipped_bytes: &[u8],
    expected_sha256: &str,
) -> Result<SyncSnapshot, String> {
    let json_bytes = decompress_with_limit(gzipped_bytes, MAX_SNAPSHOT_JSON_BYTES)?;

    let actual_sha256 = compute_sha256_hex(&json_bytes);
    if actual_sha256 != expected_sha256 {
        return Err(format!(
            "Remote snapshot checksum mismatch (expected {expected_sha256}, got {actual_sha256})"
        ));
    }

    let json = String::from_utf8(json_bytes)
        .map_err(|e| format!("Remote snapshot is not valid UTF-8 JSON: {e}"))?;
    sync_snapshot::parse_snapshot_json(&json)
}

pub(crate) fn decompress_with_limit(gzipped_bytes: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let decoder = GzDecoder::new(gzipped_bytes);
    let mut limited = decoder.take(limit as u64 + 1);
    let mut bytes = Vec::new();
    limited
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to decompress snapshot archive: {e}"))?;
    if bytes.len() > limit {
        return Err(format!(
            "Remote snapshot expands beyond the supported {limit} byte limit"
        ));
    }
    Ok(bytes)
}

pub fn validate_remote_manifest_compatibility(manifest: &RemoteSyncManifest) -> Result<(), String> {
    if manifest.sync_protocol_version != SYNC_PROTOCOL_VERSION {
        return Err(format!(
            "Unsupported sync protocol version {} (expected {})",
            manifest.sync_protocol_version, SYNC_PROTOCOL_VERSION
        ));
    }

    if manifest.db_schema_version < 1 {
        return Err(format!(
            "Remote manifest has invalid DB schema version {}",
            manifest.db_schema_version
        ));
    }
    if manifest.db_schema_version > db::CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "Remote manifest requires unsupported DB schema version {} (local supports {})",
            manifest.db_schema_version,
            db::CURRENT_SCHEMA_VERSION
        ));
    }
    if manifest.profile_id.trim().is_empty() {
        return Err("Remote manifest has a blank profile id".to_string());
    }
    if manifest.snapshot_id.trim().is_empty() {
        return Err("Remote manifest has a blank snapshot id".to_string());
    }
    if manifest.remote_generation < 1 {
        return Err(format!(
            "Remote manifest has invalid generation {}",
            manifest.remote_generation
        ));
    }
    if manifest.remote_generation == i64::MAX {
        return Err("Remote manifest generation is exhausted".to_string());
    }

    Ok(())
}

pub fn next_remote_generation(current: i64) -> Result<i64, String> {
    current
        .checked_add(1)
        .filter(|generation| *generation > 0)
        .ok_or_else(|| format!("Remote manifest generation {current} cannot be incremented"))
}

pub fn validate_remote_snapshot_compatibility(snapshot: &SyncSnapshot) -> Result<(), String> {
    if snapshot.sync_protocol_version != SYNC_PROTOCOL_VERSION {
        return Err(format!(
            "Unsupported sync protocol version {} (expected {})",
            snapshot.sync_protocol_version, SYNC_PROTOCOL_VERSION
        ));
    }

    if snapshot.db_schema_version < 1 {
        return Err(format!(
            "Remote snapshot has invalid DB schema version {}",
            snapshot.db_schema_version
        ));
    }
    if snapshot.db_schema_version > db::CURRENT_SCHEMA_VERSION {
        return Err(format!(
            "Remote snapshot requires unsupported DB schema version {} (local supports {})",
            snapshot.db_schema_version,
            db::CURRENT_SCHEMA_VERSION
        ));
    }
    if snapshot.snapshot_id.trim().is_empty() {
        return Err("Remote snapshot has a blank snapshot id".to_string());
    }
    if snapshot.profile.profile_id.trim().is_empty() {
        return Err("Remote snapshot has a blank profile id".to_string());
    }

    let mut identities: BTreeMap<(&str, &str), &str> = BTreeMap::new();
    let mut activity_uids = BTreeSet::new();
    let mut milestone_uids = BTreeSet::new();
    for (uid, media) in &snapshot.library {
        if uid.trim().is_empty() {
            return Err("Remote snapshot contains media with a blank sync UID".to_string());
        }
        if uid != &media.uid {
            return Err(format!(
                "Remote snapshot library key '{uid}' does not match media uid '{}'",
                media.uid
            ));
        }
        if media.title.trim().is_empty() {
            return Err(format!("Remote snapshot media '{uid}' has a blank title"));
        }
        let normalized_variant = media.variant.trim();
        if identities
            .insert((media.title.as_str(), normalized_variant), uid.as_str())
            .is_some()
        {
            let label = if normalized_variant.is_empty() {
                media.title.clone()
            } else {
                format!("{} — {}", media.title, normalized_variant)
            };
            return Err(format!(
                "Remote snapshot contains more than one media entry using '{label}'"
            ));
        }
        if let Some(hash) = media.cover_blob_sha256.as_deref() {
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return Err(format!(
                    "Remote snapshot media '{uid}' has an invalid cover checksum"
                ));
            }
        }
        for activity in &media.activities {
            if activity.uid.trim().is_empty() {
                return Err(format!(
                    "Remote snapshot media '{uid}' contains an activity with a blank sync UID"
                ));
            }
            if !activity_uids.insert(activity.uid.as_str()) {
                return Err(format!(
                    "Remote snapshot contains duplicate activity sync UID '{}'",
                    activity.uid
                ));
            }
        }
        for milestone in &media.milestones {
            if milestone.uid.trim().is_empty() {
                return Err(format!(
                    "Remote snapshot media '{uid}' contains a milestone with a blank sync UID"
                ));
            }
            if !milestone_uids.insert(milestone.uid.as_str()) {
                return Err(format!(
                    "Remote snapshot contains duplicate milestone sync UID '{}'",
                    milestone.uid
                ));
            }
        }
    }
    let mut tombstone_uids = BTreeSet::new();
    for tombstone in &snapshot.tombstones {
        if tombstone.media_uid.trim().is_empty() {
            return Err("Remote snapshot contains a tombstone with a blank media UID".to_string());
        }
        if !tombstone_uids.insert(tombstone.media_uid.as_str()) {
            return Err(format!(
                "Remote snapshot contains duplicate tombstones for media '{}'",
                tombstone.media_uid
            ));
        }
        if snapshot.library.contains_key(&tombstone.media_uid) {
            return Err(format!(
                "Remote snapshot contains both live media and a tombstone for '{}'",
                tombstone.media_uid
            ));
        }
    }

    Ok(())
}

pub(crate) fn compute_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut output, "{byte:02x}");
    }
    output
}

pub(crate) fn validate_cover_blob_size(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > MAX_SYNC_COVER_BLOB_BYTES {
        Err(format!(
            "Cover blob exceeds the supported {} byte limit",
            MAX_SYNC_COVER_BLOB_BYTES
        ))
    } else {
        Ok(())
    }
}
