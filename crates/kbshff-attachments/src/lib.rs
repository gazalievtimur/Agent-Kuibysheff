//! On-disk chat attachments for one agent home.
//!
//! Bytes live at `attachments/<id>/blob`. History and provider requests store
//! metadata only. `storage_ref` is a home-relative path and is not a client input.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Manifest schema written by Studio and read by the CLI.
pub const MANIFEST_VERSION: u32 = 1;
/// Maximum files accepted for one user message.
pub const MAX_FILES_PER_MESSAGE: usize = 10;
/// Maximum size of one attachment.
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Maximum combined size of attachments on one message.
pub const MAX_MESSAGE_BYTES: u64 = 50 * 1024 * 1024;
/// Maximum total size of ready blobs under one agent home.
pub const MAX_STORE_BYTES: u64 = 500 * 1024 * 1024;
/// Studio rejects additional uploads once this many are in flight for an agent.
pub const MAX_PARALLEL_UPLOADS: usize = 2;
/// How long an unreferenced or unfinished attachment is kept.
pub const UNBOUND_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

const LOCK_STALE: Duration = Duration::from_secs(120);
const NAME_LIMIT: usize = 200;

/// Why an attachment could not be stored, read, or verified.
#[derive(Debug, Error)]
pub enum AttachmentError {
    /// The id, name, manifest, or path failed validation.
    #[error("{0}")]
    Invalid(String),
    /// No attachment with this id is ready in the home.
    #[error("attachment `{0}` was not found")]
    NotFound(String),
    /// The attachment is in the saved history or an active run.
    #[error("attachment `{0}` is in use")]
    InUse(String),
    /// The file is empty or larger than the per-file limit.
    #[error("{0}")]
    Size(String),
    /// Publishing the blob would exceed the home store quota.
    #[error("attachment store is full ({used_bytes} of {limit_bytes} bytes)")]
    Quota { used_bytes: u64, limit_bytes: u64 },
    /// Bytes, size, hash, or declared type do not match the metadata.
    #[error("attachment `{id}` failed integrity check: {reason}")]
    Integrity { id: String, reason: String },
    /// A path component is a symlink, junction, or other reparse point.
    #[error("symlink or reparse point is not allowed in attachment storage")]
    ReparsePoint,
    /// The store lock could not be acquired.
    #[error("attachment store is busy")]
    Busy,
    /// A filesystem operation failed.
    #[error("attachment storage error for `{path}`: {source}")]
    Io {
        /// Path associated with the failure.
        path: String,
        /// Underlying IO error.
        #[source]
        source: io::Error,
    },
}

/// Server-classified content kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttachmentKind {
    /// PNG, JPEG, WebP, or GIF signature.
    Image,
    /// UTF-8 text without NUL bytes.
    Text,
    /// Any other byte sequence.
    Binary,
}

impl AttachmentKind {
    /// Stable label used in the model prompt.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Text => "text",
            Self::Binary => "binary",
        }
    }
}

/// Metadata stored in history and in the attachment manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// Server-generated `att-` id.
    pub id: String,
    /// Display name. This is not a storage path.
    pub name: String,
    /// Sniffed media type, or `application/octet-stream`.
    pub media_type: String,
    /// Exact blob length.
    pub size_bytes: u64,
    /// Sniffed kind.
    pub kind: AttachmentKind,
    /// Home-relative blob path. Clients must not supply this.
    #[serde(default)]
    pub storage_ref: String,
    /// Lowercase hex SHA-256 of the blob.
    pub sha256: String,
}

/// Browser-facing metadata. Internal paths are omitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    /// Server-generated id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Sniffed media type.
    pub media_type: String,
    /// Exact blob length.
    pub size_bytes: u64,
    /// Sniffed kind.
    pub kind: AttachmentKind,
    /// Whether the blob is present and matches its metadata.
    pub available: bool,
}

impl Attachment {
    /// Projection safe to return to the browser.
    #[must_use]
    pub fn info(&self, available: bool) -> AttachmentInfo {
        AttachmentInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            media_type: self.media_type.clone(),
            size_bytes: self.size_bytes,
            kind: self.kind,
            available,
        }
    }
}

/// Versioned list of attachments passed from Studio to `kbshff run`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentManifest {
    /// Schema version. Only [`MANIFEST_VERSION`] is accepted.
    pub version: u32,
    /// Agent that owns the home.
    pub agent_id: String,
    /// Attachments already copied into that home.
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum StoredState {
    Pending,
    Ready,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredMeta {
    id: String,
    name: String,
    media_type: String,
    size_bytes: u64,
    kind: AttachmentKind,
    storage_ref: String,
    sha256: String,
    created_at_ms: u128,
    state: StoredState,
}

impl StoredMeta {
    fn attachment(&self) -> Attachment {
        Attachment {
            id: self.id.clone(),
            name: self.name.clone(),
            media_type: self.media_type.clone(),
            size_bytes: self.size_bytes,
            kind: self.kind,
            storage_ref: self.storage_ref.clone(),
            sha256: self.sha256.clone(),
        }
    }
}

struct Sniff {
    prefix: Vec<u8>,
    magic: Option<(AttachmentKind, String)>,
    utf8_ok: bool,
    carry: Vec<u8>,
}

impl Sniff {
    fn new() -> Self {
        Self {
            prefix: Vec::with_capacity(16),
            magic: None,
            utf8_ok: true,
            carry: Vec::new(),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if self.prefix.len() < 16 {
            let need = 16 - self.prefix.len();
            let take = need.min(chunk.len());
            self.prefix.extend_from_slice(&chunk[..take]);
            if self.prefix.len() >= 12 {
                self.magic = sniff_magic(&self.prefix);
            }
        }
        if self.magic.is_some() || !self.utf8_ok {
            return;
        }
        if chunk.contains(&0) {
            self.utf8_ok = false;
            return;
        }
        self.carry.extend_from_slice(chunk);
        match std::str::from_utf8(&self.carry) {
            Ok(_) => self.carry.clear(),
            Err(error) if error.error_len().is_none() => {
                let valid = error.valid_up_to();
                self.carry.drain(..valid);
            }
            Err(_) => self.utf8_ok = false,
        }
    }

    fn finish(&mut self) -> (AttachmentKind, String) {
        if self.magic.is_none() {
            self.magic = sniff_magic(&self.prefix);
        }
        if let Some(found) = self.magic.clone() {
            return found;
        }
        if self.utf8_ok && self.carry.is_empty() && !is_active_markup(&self.prefix) {
            (AttachmentKind::Text, "text/plain".to_string())
        } else {
            (
                AttachmentKind::Binary,
                "application/octet-stream".to_string(),
            )
        }
    }
}

/// Streaming writer that publishes one attachment on [`AttachmentWriter::finish`].
pub struct AttachmentWriter {
    dir: Dir,
    id: String,
    name: String,
    created_at_ms: u128,
    file: Option<cap_std::fs::File>,
    hasher: Sha256,
    size: u64,
    sniff: Sniff,
    finished: bool,
}

impl AttachmentWriter {
    /// Creates a pending directory under `home/attachments`.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError`] when the home cannot be opened or the store is busy.
    pub fn begin(home: &Path, display_name: &str) -> Result<Self, AttachmentError> {
        let dir = open_home(home)?;
        ensure_attachments_dir(&dir)?;
        let _lock = StoreLock::hold(&dir)?;
        let id = unused_id(&dir)?;
        let folder = id_dir(&id);
        dir.create_dir(&folder)
            .map_err(|source| AttachmentError::Io {
                path: folder.clone(),
                source,
            })?;
        let created_at_ms = now_ms();
        let name = sanitize_name(display_name);
        let pending = StoredMeta {
            id: id.clone(),
            name: name.clone(),
            media_type: "application/octet-stream".to_string(),
            size_bytes: 0,
            kind: AttachmentKind::Binary,
            storage_ref: blob_rel(&id),
            sha256: String::new(),
            created_at_ms,
            state: StoredState::Pending,
        };
        write_meta(&dir, &pending)?;
        let partial = partial_rel(&id);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let file = dir
            .open_with(&partial, &options)
            .map_err(|source| AttachmentError::Io {
                path: partial,
                source,
            })?;
        drop(_lock);
        Ok(Self {
            dir,
            id,
            name,
            created_at_ms,
            file: Some(file),
            hasher: Sha256::new(),
            size: 0,
            sniff: Sniff::new(),
            finished: false,
        })
    }

    /// Appends one chunk. The writer deletes the pending directory if this fails and it is dropped.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError::Size`] when the file would exceed [`MAX_FILE_BYTES`].
    pub fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), AttachmentError> {
        let len = u64::try_from(chunk.len()).map_err(|_| {
            AttachmentError::Size(format!(
                "attachment chunk exceeds the {MAX_FILE_BYTES} byte limit"
            ))
        })?;
        let next = self.size.saturating_add(len);
        if next > MAX_FILE_BYTES {
            return Err(AttachmentError::Size(format!(
                "attachment `{}` exceeds the {MAX_FILE_BYTES} byte limit",
                self.name
            )));
        }
        let Some(file) = self.file.as_mut() else {
            return Err(AttachmentError::Invalid(
                "attachment upload is already finished".to_string(),
            ));
        };
        file.write_all(chunk)
            .map_err(|source| AttachmentError::Io {
                path: partial_rel(&self.id),
                source,
            })?;
        self.hasher.update(chunk);
        self.sniff.push(chunk);
        self.size = next;
        Ok(())
    }

    /// Hashes the blob, checks the store quota, and marks the attachment ready.
    ///
    /// # Errors
    ///
    /// Returns [`AttachmentError`] for an empty file, a quota miss, or a filesystem failure.
    pub fn finish(mut self) -> Result<Attachment, AttachmentError> {
        if self.size == 0 {
            return Err(AttachmentError::Size(format!(
                "attachment `{}` is empty",
                self.name
            )));
        }
        let mut file = self.file.take().ok_or_else(|| {
            AttachmentError::Invalid("attachment upload is already finished".to_string())
        })?;
        file.flush().map_err(|source| AttachmentError::Io {
            path: partial_rel(&self.id),
            source,
        })?;
        file.sync_all().map_err(|source| AttachmentError::Io {
            path: partial_rel(&self.id),
            source,
        })?;
        drop(file);
        let partial = partial_rel(&self.id);
        let blob = blob_rel(&self.id);
        self.dir
            .rename(&partial, &self.dir, &blob)
            .map_err(|source| AttachmentError::Io {
                path: blob.clone(),
                source,
            })?;
        let (kind, media_type) = self.sniff.finish();
        let sha256 = hex_encode(&self.hasher.clone().finalize());
        let attachment = Attachment {
            id: self.id.clone(),
            name: self.name.clone(),
            media_type,
            size_bytes: self.size,
            kind,
            storage_ref: blob,
            sha256,
        };
        let _lock = StoreLock::hold(&self.dir)?;
        let used = ready_bytes(&self.dir)?;
        let total = used.saturating_add(self.size);
        if total > MAX_STORE_BYTES {
            return Err(AttachmentError::Quota {
                used_bytes: used,
                limit_bytes: MAX_STORE_BYTES,
            });
        }
        write_meta(
            &self.dir,
            &StoredMeta {
                id: attachment.id.clone(),
                name: attachment.name.clone(),
                media_type: attachment.media_type.clone(),
                size_bytes: attachment.size_bytes,
                kind: attachment.kind,
                storage_ref: attachment.storage_ref.clone(),
                sha256: attachment.sha256.clone(),
                created_at_ms: self.created_at_ms,
                state: StoredState::Ready,
            },
        )?;
        self.finished = true;
        Ok(attachment)
    }
}

impl Drop for AttachmentWriter {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.file.take();
        let _ = self.dir.remove_dir_all(id_dir(&self.id));
    }
}

/// Copies a regular file into the agent home.
///
/// # Errors
///
/// Returns [`AttachmentError`] when the source is missing, a link, empty, too large, or the copy fails.
pub fn ingest_path(
    home: &Path,
    source: &Path,
    display_name: Option<&str>,
) -> Result<Attachment, AttachmentError> {
    let meta = std::fs::symlink_metadata(source).map_err(|source_err| AttachmentError::Io {
        path: source.display().to_string(),
        source: source_err,
    })?;
    if is_reparse_std(&meta) || !meta.is_file() {
        return Err(AttachmentError::ReparsePoint);
    }
    if meta.len() == 0 {
        return Err(AttachmentError::Size("attachment is empty".to_string()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(AttachmentError::Size(format!(
            "attachment exceeds the {MAX_FILE_BYTES} byte limit"
        )));
    }
    let name = match display_name {
        Some(name) => sanitize_name(name),
        None => source
            .file_name()
            .and_then(|value| value.to_str())
            .map(sanitize_name)
            .unwrap_or_else(|| "file".to_string()),
    };
    let mut input = std::fs::File::open(source).map_err(|source_err| AttachmentError::Io {
        path: source.display().to_string(),
        source: source_err,
    })?;
    let mut writer = AttachmentWriter::begin(home, &name)?;
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = input
            .read(&mut buf)
            .map_err(|source_err| AttachmentError::Io {
                path: source.display().to_string(),
                source: source_err,
            })?;
        if read == 0 {
            break;
        }
        writer.write_chunk(&buf[..read])?;
    }
    writer.finish()
}

/// Checks count and total size for one message.
///
/// # Errors
///
/// Returns [`AttachmentError::Size`] when either limit is exceeded.
pub fn check_message_limits(attachments: &[Attachment]) -> Result<(), AttachmentError> {
    if attachments.len() > MAX_FILES_PER_MESSAGE {
        return Err(AttachmentError::Size(format!(
            "message has {} attachments; limit is {MAX_FILES_PER_MESSAGE}",
            attachments.len()
        )));
    }
    let total = attachments
        .iter()
        .fold(0_u64, |sum, item| sum.saturating_add(item.size_bytes));
    if total > MAX_MESSAGE_BYTES {
        return Err(AttachmentError::Size(format!(
            "attachments total {total} bytes; limit is {MAX_MESSAGE_BYTES}"
        )));
    }
    Ok(())
}

/// Loads a manifest and re-checks every blob against its hash.
///
/// # Errors
///
/// Returns [`AttachmentError`] when the manifest is outside the home, the schema is wrong,
/// or any blob fails verification.
pub fn load_manifest(
    home: &Path,
    manifest_path: &Path,
    expected_agent: &str,
) -> Result<Vec<Attachment>, AttachmentError> {
    let dir = open_home(home)?;
    let relative = home_relative(home, manifest_path)?;
    reject_reparse_chain(&dir, &relative)?;
    let mut file = dir.open(&relative).map_err(|_| {
        AttachmentError::Invalid("attachment manifest is not inside the home".to_string())
    })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| AttachmentError::Io {
            path: relative,
            source,
        })?;
    let manifest: AttachmentManifest = serde_json::from_slice(&bytes).map_err(|error| {
        AttachmentError::Invalid(format!("attachment manifest is invalid: {error}"))
    })?;
    if manifest.version != MANIFEST_VERSION {
        return Err(AttachmentError::Invalid(format!(
            "unsupported attachment manifest version {}",
            manifest.version
        )));
    }
    if manifest.agent_id != expected_agent {
        return Err(AttachmentError::Invalid(
            "attachment manifest belongs to another agent".to_string(),
        ));
    }
    check_message_limits(&manifest.attachments)?;
    for attachment in &manifest.attachments {
        verify(home, attachment)?;
    }
    Ok(manifest.attachments)
}

/// Writes a manifest inside the home using a temporary file and replace.
///
/// # Errors
///
/// Returns [`AttachmentError`] when the destination escapes the home or the write fails.
pub fn write_manifest(
    home: &Path,
    destination: &Path,
    agent_id: &str,
    attachments: &[Attachment],
) -> Result<(), AttachmentError> {
    check_message_limits(attachments)?;
    let manifest = AttachmentManifest {
        version: MANIFEST_VERSION,
        agent_id: agent_id.to_string(),
        attachments: attachments.to_vec(),
    };
    let payload = serde_json::to_vec_pretty(&manifest)
        .map_err(|error| AttachmentError::Invalid(error.to_string()))?;
    let dir = open_home(home)?;
    let relative = home_relative(home, destination)?;
    if let Some(parent) = Path::new(&relative).parent() {
        if parent.as_os_str().is_empty() {
            return Err(AttachmentError::Invalid(
                "attachment manifest must live inside the home".to_string(),
            ));
        }
        dir.create_dir_all(parent)
            .map_err(|source| AttachmentError::Io {
                path: parent.display().to_string(),
                source,
            })?;
    }
    let temp = format!("{relative}.{}.tmp", std::process::id());
    dir.write(&temp, &payload)
        .map_err(|source| AttachmentError::Io {
            path: temp.clone(),
            source,
        })?;
    dir.rename(&temp, &dir, &relative)
        .map_err(|source| AttachmentError::Io {
            path: relative,
            source,
        })?;
    Ok(())
}

/// Reads one ready attachment by id.
///
/// # Errors
///
/// Returns [`AttachmentError::NotFound`] when the id or blob is absent.
pub fn load_ready(home: &Path, id: &str) -> Result<Attachment, AttachmentError> {
    if !is_attachment_id(id) {
        return Err(AttachmentError::NotFound(id.to_string()));
    }
    let dir = open_home(home)?;
    let meta = read_meta(&dir, id)?;
    if meta.state != StoredState::Ready {
        return Err(AttachmentError::NotFound(id.to_string()));
    }
    let attachment = meta.attachment();
    verify(home, &attachment)?;
    Ok(attachment)
}

/// Reads a verified blob for an inline image request.
///
/// # Errors
///
/// Returns [`AttachmentError`] when verification fails.
pub fn read_verified(home: &Path, attachment: &Attachment) -> Result<Vec<u8>, AttachmentError> {
    verify(home, attachment)?;
    let dir = open_home(home)?;
    reject_reparse_chain(&dir, &attachment.storage_ref)?;
    let mut file = dir
        .open(&attachment.storage_ref)
        .map_err(|_| AttachmentError::NotFound(attachment.id.clone()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|source| AttachmentError::Io {
            path: attachment.storage_ref.clone(),
            source,
        })?;
    Ok(bytes)
}

/// Confirms the blob exists, matches the hash, and matches the sniffed type.
///
/// # Errors
///
/// Returns [`AttachmentError`] when the path, type, size, or hash does not match.
pub fn verify(home: &Path, attachment: &Attachment) -> Result<(), AttachmentError> {
    if !is_attachment_id(&attachment.id) || attachment.storage_ref != blob_rel(&attachment.id) {
        return Err(AttachmentError::Integrity {
            id: attachment.id.clone(),
            reason: "storage path does not match the attachment id".to_string(),
        });
    }
    let dir = open_home(home)?;
    reject_reparse_chain(&dir, &attachment.storage_ref)?;
    let mut file = dir
        .open(&attachment.storage_ref)
        .map_err(|_| AttachmentError::NotFound(attachment.id.clone()))?;
    let meta = file.metadata().map_err(|source| AttachmentError::Io {
        path: attachment.storage_ref.clone(),
        source,
    })?;
    if !meta.is_file() || is_reparse_cap(&meta) {
        return Err(AttachmentError::ReparsePoint);
    }
    let mut hasher = Sha256::new();
    let mut sniff = Sniff::new();
    let mut size = 0_u64;
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf).map_err(|source| AttachmentError::Io {
            path: attachment.storage_ref.clone(),
            source,
        })?;
        if read == 0 {
            break;
        }
        let len = u64::try_from(read).unwrap_or(u64::MAX);
        size = size.saturating_add(len);
        if size > MAX_FILE_BYTES {
            return Err(AttachmentError::Size(format!(
                "attachment `{}` exceeds the {MAX_FILE_BYTES} byte limit",
                attachment.name
            )));
        }
        hasher.update(&buf[..read]);
        sniff.push(&buf[..read]);
    }
    if size != attachment.size_bytes {
        return Err(AttachmentError::Integrity {
            id: attachment.id.clone(),
            reason: "size does not match the blob".to_string(),
        });
    }
    let actual = hex_encode(&hasher.finalize());
    if actual != attachment.sha256 {
        return Err(AttachmentError::Integrity {
            id: attachment.id.clone(),
            reason: "sha256 does not match the blob".to_string(),
        });
    }
    let (kind, media_type) = sniff.finish();
    if kind != attachment.kind || media_type != attachment.media_type {
        return Err(AttachmentError::Integrity {
            id: attachment.id.clone(),
            reason: "sniffed type does not match metadata".to_string(),
        });
    }
    Ok(())
}

/// Deletes one attachment that is not referenced and not part of the active run.
///
/// # Errors
///
/// Returns [`AttachmentError::NotFound`] or [`AttachmentError::InUse`].
pub fn delete_unbound(
    home: &Path,
    id: &str,
    referenced: &BTreeSet<String>,
    active: &BTreeSet<String>,
) -> Result<(), AttachmentError> {
    if !is_attachment_id(id) {
        return Err(AttachmentError::NotFound(id.to_string()));
    }
    if referenced.contains(id) || active.contains(id) {
        return Err(AttachmentError::InUse(id.to_string()));
    }
    let dir = open_home(home)?;
    if dir.symlink_metadata(id_dir(id)).is_err() {
        return Err(AttachmentError::NotFound(id.to_string()));
    }
    reject_reparse_chain(&dir, &id_dir(id))?;
    dir.remove_dir_all(id_dir(id))
        .map_err(|source| AttachmentError::Io {
            path: id_dir(id),
            source,
        })
}

/// Removes stale pending uploads and ready blobs that history no longer references.
///
/// A missing history means nothing is referenced. An unreadable history deletes nothing.
///
/// # Errors
///
/// Returns [`AttachmentError`] when the history exists but cannot be parsed, or a directory cannot be removed.
pub fn sweep(
    home: &Path,
    history_path: &Path,
    active: &BTreeSet<String>,
    now: SystemTime,
) -> Result<usize, AttachmentError> {
    let referenced = if history_path.exists() {
        let bytes = std::fs::read(history_path).map_err(|source| AttachmentError::Io {
            path: history_path.display().to_string(),
            source,
        })?;
        referenced_ids(&bytes)?
    } else {
        BTreeSet::new()
    };
    let dir = open_home(home)?;
    if dir.symlink_metadata("attachments").is_err() {
        return Ok(0);
    }
    reject_reparse_chain(&dir, "attachments")?;
    let entries = dir
        .read_dir("attachments")
        .map_err(|source| AttachmentError::Io {
            path: "attachments".to_string(),
            source,
        })?;
    let mut removed = 0_usize;
    for entry in entries {
        let entry = entry.map_err(|source| AttachmentError::Io {
            path: "attachments".to_string(),
            source,
        })?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        let id = id.to_string();
        let id = id.as_str();
        if !is_attachment_id(id) || active.contains(id) {
            continue;
        }
        let meta = read_meta(&dir, id).ok();
        let created = meta.as_ref().map_or_else(
            || entry_modified(&entry),
            |item| {
                SystemTime::UNIX_EPOCH
                    + Duration::from_millis(u64::try_from(item.created_at_ms).unwrap_or(0))
            },
        );
        let old = now.duration_since(created).unwrap_or(Duration::ZERO) >= UNBOUND_RETENTION;
        if !old {
            continue;
        }
        let ready = meta.is_some_and(|item| item.state == StoredState::Ready);
        if ready && referenced.contains(id) {
            continue;
        }
        dir.remove_dir_all(id_dir(id))
            .map_err(|source| AttachmentError::Io {
                path: id_dir(id),
                source,
            })?;
        removed += 1;
    }
    Ok(removed)
}

/// Collects attachment ids from a chat history document.
///
/// # Errors
///
/// Returns [`AttachmentError::Invalid`] when the document is not a history object.
pub fn referenced_ids(bytes: &[u8]) -> Result<BTreeSet<String>, AttachmentError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| AttachmentError::Invalid(format!("chat history is invalid: {error}")))?;
    let Some(messages) = value.get("messages").and_then(serde_json::Value::as_array) else {
        return Err(AttachmentError::Invalid(
            "chat history messages must be an array".to_string(),
        ));
    };
    let mut ids = BTreeSet::new();
    for message in messages {
        let Some(list) = message
            .get("attachments")
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        for item in list {
            if let Some(id) = item.get("id").and_then(serde_json::Value::as_str) {
                ids.insert(id.to_string());
            }
        }
    }
    Ok(ids)
}

/// Whether `id` is an `att-` id with 32 hex characters.
#[must_use]
pub fn is_attachment_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("att-") else {
        return false;
    };
    rest.len() == 32 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Home-relative blob path for `id`.
#[must_use]
pub fn blob_rel(id: &str) -> String {
    format!("attachments/{id}/blob")
}

fn id_dir(id: &str) -> String {
    format!("attachments/{id}")
}

fn partial_rel(id: &str) -> String {
    format!("attachments/{id}/blob.partial")
}

fn meta_rel(id: &str) -> String {
    format!("attachments/{id}/meta.json")
}

fn open_home(home: &Path) -> Result<Dir, AttachmentError> {
    Dir::open_ambient_dir(home, cap_std::ambient_authority()).map_err(|source| {
        AttachmentError::Io {
            path: home.display().to_string(),
            source,
        }
    })
}

fn ensure_attachments_dir(dir: &Dir) -> Result<(), AttachmentError> {
    match dir.symlink_metadata("attachments") {
        Ok(meta) => {
            if is_reparse_cap(&meta) || !meta.is_dir() {
                return Err(AttachmentError::ReparsePoint);
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => dir
            .create_dir("attachments")
            .map_err(|source| AttachmentError::Io {
                path: "attachments".to_string(),
                source,
            }),
        Err(source) => Err(AttachmentError::Io {
            path: "attachments".to_string(),
            source,
        }),
    }
}

fn unused_id(dir: &Dir) -> Result<String, AttachmentError> {
    for _ in 0..8 {
        let id = new_id()?;
        if dir.symlink_metadata(id_dir(&id)).is_err() {
            return Ok(id);
        }
    }
    Err(AttachmentError::Busy)
}

fn new_id() -> Result<String, AttachmentError> {
    let mut bytes = [0_u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|error| {
        AttachmentError::Invalid(format!("failed to generate an attachment id: {error}"))
    })?;
    Ok(format!("att-{}", hex_encode(&bytes)))
}

fn write_meta(dir: &Dir, meta: &StoredMeta) -> Result<(), AttachmentError> {
    let path = meta_rel(&meta.id);
    let payload = serde_json::to_vec_pretty(meta)
        .map_err(|error| AttachmentError::Invalid(error.to_string()))?;
    dir.write(&path, payload)
        .map_err(|source| AttachmentError::Io { path, source })
}

fn read_meta(dir: &Dir, id: &str) -> Result<StoredMeta, AttachmentError> {
    let path = meta_rel(id);
    reject_reparse_chain(dir, &path)?;
    let bytes = dir
        .read(&path)
        .map_err(|_| AttachmentError::NotFound(id.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|_| AttachmentError::NotFound(id.to_string()))
}

fn ready_bytes(dir: &Dir) -> Result<u64, AttachmentError> {
    let entries = match dir.read_dir("attachments") {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(source) => {
            return Err(AttachmentError::Io {
                path: "attachments".to_string(),
                source,
            })
        }
    };
    let mut total = 0_u64;
    for entry in entries {
        let entry = entry.map_err(|source| AttachmentError::Io {
            path: "attachments".to_string(),
            source,
        })?;
        let name = entry.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        let id = id.to_string();
        if !is_attachment_id(&id) {
            continue;
        }
        let Ok(meta) = read_meta(dir, &id) else {
            continue;
        };
        if meta.state == StoredState::Ready {
            total = total.saturating_add(meta.size_bytes);
        }
    }
    Ok(total)
}

fn reject_reparse_chain(dir: &Dir, relative: &str) -> Result<(), AttachmentError> {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return Err(AttachmentError::Invalid(
            "attachment path must stay inside the home".to_string(),
        ));
    }
    let mut acc = String::new();
    for part in relative.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(AttachmentError::Invalid(
                "attachment path must stay inside the home".to_string(),
            ));
        }
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        match dir.symlink_metadata(&acc) {
            Ok(meta) if is_reparse_cap(&meta) => return Err(AttachmentError::ReparsePoint),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(AttachmentError::Io { path: acc, source }),
        }
    }
    Ok(())
}

fn home_relative(home: &Path, path: &Path) -> Result<String, AttachmentError> {
    let home = std::fs::canonicalize(home).map_err(|source| AttachmentError::Io {
        path: home.display().to_string(),
        source,
    })?;
    let path = if path.exists() {
        std::fs::canonicalize(path).map_err(|source| AttachmentError::Io {
            path: path.display().to_string(),
            source,
        })?
    } else if let Some(parent) = path.parent() {
        let parent = std::fs::canonicalize(parent).map_err(|source| AttachmentError::Io {
            path: parent.display().to_string(),
            source,
        })?;
        let name = path.file_name().ok_or_else(|| {
            AttachmentError::Invalid("attachment path must stay inside the home".to_string())
        })?;
        parent.join(name)
    } else {
        return Err(AttachmentError::Invalid(
            "attachment path must stay inside the home".to_string(),
        ));
    };
    let relative = path.strip_prefix(&home).map_err(|_| {
        AttachmentError::Invalid("attachment path must stay inside the home".to_string())
    })?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => {
                let text = part.to_string_lossy();
                if text.contains('\0') {
                    return Err(AttachmentError::Invalid(
                        "attachment path must stay inside the home".to_string(),
                    ));
                }
                parts.push(text.into_owned());
            }
            std::path::Component::CurDir => {}
            _ => {
                return Err(AttachmentError::Invalid(
                    "attachment path must stay inside the home".to_string(),
                ))
            }
        }
    }
    if parts.is_empty() {
        return Err(AttachmentError::Invalid(
            "attachment path must stay inside the home".to_string(),
        ));
    }
    Ok(parts.join("/"))
}

fn is_reparse_cap(meta: &cap_std::fs::Metadata) -> bool {
    if meta.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn is_reparse_std(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn entry_modified(entry: &cap_std::fs::DirEntry) -> SystemTime {
    entry
        .metadata()
        .and_then(|meta| meta.modified())
        .map(|modified| modified.into_std())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn sanitize_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars().take(NAME_LIMIT) {
        if ch.is_control() || ch == '/' || ch == '\\' {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_active_markup(prefix: &[u8]) -> bool {
    let text = String::from_utf8_lossy(prefix);
    let trimmed = text.trim_start().to_ascii_lowercase();
    trimmed.starts_with("<svg") || trimmed.starts_with("<html") || trimmed.starts_with("<!doctype")
}

fn sniff_magic(prefix: &[u8]) -> Option<(AttachmentKind, String)> {
    if prefix.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((AttachmentKind::Image, "image/png".to_string()));
    }
    if prefix.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some((AttachmentKind::Image, "image/jpeg".to_string()));
    }
    if prefix.starts_with(b"GIF87a") || prefix.starts_with(b"GIF89a") {
        return Some((AttachmentKind::Image, "image/gif".to_string()));
    }
    if prefix.len() >= 12 && prefix.starts_with(b"RIFF") && &prefix[8..12] == b"WEBP" {
        return Some((AttachmentKind::Image, "image/webp".to_string()));
    }
    if prefix.starts_with(b"%PDF") {
        return Some((AttachmentKind::Binary, "application/pdf".to_string()));
    }
    if prefix.starts_with(b"PK\x03\x04")
        || prefix.starts_with(b"PK\x05\x06")
        || prefix.starts_with(b"PK\x07\x08")
    {
        return Some((AttachmentKind::Binary, "application/zip".to_string()));
    }
    None
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

struct StoreLock {
    dir_path: PathBuf,
}

impl StoreLock {
    fn acquire(dir: &Dir) -> Result<Self, AttachmentError> {
        for _ in 0..50 {
            if Self::try_create(dir)? {
                return Ok(Self {
                    dir_path: PathBuf::from("attachments/.store.lock"),
                });
            }
            if let Ok(meta) = dir.symlink_metadata("attachments/.store.lock") {
                if let Ok(modified) = meta.modified() {
                    if modified.into_std().elapsed().unwrap_or(Duration::ZERO) > LOCK_STALE {
                        let _ = dir.remove_file("attachments/.store.lock");
                        continue;
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(AttachmentError::Busy)
    }

    fn try_create(dir: &Dir) -> Result<bool, AttachmentError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        match dir.open_with("attachments/.store.lock", &options) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(source) => Err(AttachmentError::Io {
                path: "attachments/.store.lock".to_string(),
                source,
            }),
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        // The lock file is removed by the owner that created it. The path is
        // only a marker; the open `Dir` is not kept, so removal uses std after
        // the critical section. Callers remove it explicitly when they still
        // hold `Dir`.
        let _ = &self.dir_path;
    }
}

/// Removes the store lock created by [`StoreLock::acquire`].
fn release_lock(dir: &Dir) {
    let _ = dir.remove_file("attachments/.store.lock");
}

// The lock must be released while `Dir` is still available. Wrap acquire so
// every successful lock is paired with `release_lock` via a guard that borrows `Dir`.

struct HeldLock<'a> {
    dir: &'a Dir,
}

impl StoreLock {
    fn hold(dir: &Dir) -> Result<HeldLock<'_>, AttachmentError> {
        let marker = Self::acquire(dir)?;
        // `acquire` only records the relative path. Keep the guard tied to `dir`.
        drop(marker);
        Ok(HeldLock { dir })
    }
}

impl Drop for HeldLock<'_> {
    fn drop(&mut self) {
        release_lock(self.dir);
    }
}

/// Display name with path separators and control characters removed.
#[must_use]
pub fn sanitize_display_name(name: &str) -> String {
    sanitize_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    #[test]
    fn fixture_manifest_keeps_public_field_names() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/manifest_v1.json");
        let bytes = std::fs::read(path).expect("fixture");
        let manifest: AttachmentManifest = serde_json::from_slice(&bytes).expect("manifest");
        assert_eq!(manifest.version, 1);
        assert_eq!(manifest.agent_id, "demo");
        assert_eq!(manifest.attachments.len(), 1);
        assert_eq!(
            manifest.attachments[0].storage_ref,
            "attachments/att-0123456789abcdef0123456789abcdef/blob"
        );
        assert!(!String::from_utf8(bytes)
            .expect("utf8")
            .contains("blob.partial"));
    }

    #[test]
    fn ingest_round_trips_bytes_and_keeps_unicode_names() {
        let dir = home();
        let source = dir.path().join("outside.txt");
        std::fs::write(&source, "привет").expect("source");
        let saved = ingest_path(dir.path(), &source, Some("чертёж 1.txt")).expect("ingest");
        assert_eq!(saved.name, "чертёж 1.txt");
        assert_eq!(saved.kind, AttachmentKind::Text);
        assert_eq!(saved.media_type, "text/plain");
        let bytes = read_verified(dir.path(), &saved).expect("read");
        assert_eq!(bytes, "привет".as_bytes());
        let again = ingest_path(dir.path(), &source, Some("чертёж 1.txt")).expect("second");
        assert_ne!(saved.id, again.id);
    }

    #[test]
    fn png_signature_is_an_image_and_svg_is_binary() {
        let dir = home();
        let png = dir.path().join("a.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").expect("png");
        let saved = ingest_path(dir.path(), &png, None).expect("png ingest");
        assert_eq!(saved.kind, AttachmentKind::Image);
        assert_eq!(saved.media_type, "image/png");

        let svg = dir.path().join("a.svg");
        std::fs::write(&svg, b"<svg xmlns='http://www.w3.org/2000/svg'></svg>").expect("svg");
        let saved = ingest_path(dir.path(), &svg, None).expect("svg ingest");
        assert_eq!(saved.kind, AttachmentKind::Binary);
        assert_ne!(saved.media_type, "image/svg+xml");
    }

    #[test]
    fn empty_and_over_limit_uploads_are_rejected_and_not_published() {
        let dir = home();
        let writer = AttachmentWriter::begin(dir.path(), "empty.bin").expect("begin");
        let error = writer.finish().expect_err("empty");
        assert!(matches!(error, AttachmentError::Size(_)));
        let left = std::fs::read_dir(dir.path().join("attachments")).expect("list");
        let published = left
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_str().is_some_and(is_attachment_id));
        assert!(!published);

        let mut writer = AttachmentWriter::begin(dir.path(), "big.bin").expect("begin");
        let chunk = vec![1_u8; 1024 * 1024];
        for _ in 0..20 {
            writer.write_chunk(&chunk).expect("20 MiB");
        }
        let error = writer.write_chunk(&[1]).expect_err("one more byte");
        assert!(matches!(error, AttachmentError::Size(_)));
    }

    #[test]
    fn forged_parent_path_and_checksum_mismatch_are_rejected() {
        let dir = home();
        let source = dir.path().join("note.txt");
        std::fs::write(&source, b"abc").expect("source");
        let saved = ingest_path(dir.path(), &source, Some("note.txt")).expect("ingest");
        let mut forged = saved.clone();
        forged.storage_ref = format!("attachments/{}/../../note.txt", saved.id);
        assert!(verify(dir.path(), &forged).is_err());
        forged.storage_ref = saved.storage_ref.clone();
        forged.sha256 = "00".repeat(32);
        assert!(matches!(
            verify(dir.path(), &forged),
            Err(AttachmentError::Integrity { .. })
        ));
    }

    #[test]
    fn sweep_keeps_referenced_and_fresh_files() {
        let dir = home();
        let source = dir.path().join("note.txt");
        std::fs::write(&source, b"abc").expect("source");
        let saved = ingest_path(dir.path(), &source, Some("note.txt")).expect("ingest");
        let history = dir.path().join("logs/chat_history.json");
        std::fs::create_dir_all(history.parent().expect("parent")).expect("logs");
        let body = format!(
            r#"{{"schema_version":3,"messages":[{{"role":"user","content":"hi","attachments":[{{"id":"{}","name":"note.txt","media_type":"text/plain","size_bytes":3,"kind":"text","storage_ref":"{}","sha256":"{}"}}]}}]}}"#,
            saved.id, saved.storage_ref, saved.sha256
        );
        std::fs::write(&history, body).expect("history");
        let removed =
            sweep(dir.path(), &history, &BTreeSet::new(), SystemTime::now()).expect("sweep");
        assert_eq!(removed, 0);
        assert!(load_ready(dir.path(), &saved.id).is_ok());

        let future = SystemTime::now() + UNBOUND_RETENTION + Duration::from_secs(5);
        std::fs::remove_file(&history).expect("drop history");
        let removed = sweep(dir.path(), &history, &BTreeSet::new(), future).expect("sweep old");
        assert_eq!(removed, 1);
        assert!(load_ready(dir.path(), &saved.id).is_err());
    }

    #[test]
    fn message_limits_use_the_published_boundary() {
        let sample = Attachment {
            id: "att-0123456789abcdef0123456789abcdef".to_string(),
            name: "a".to_string(),
            media_type: "text/plain".to_string(),
            size_bytes: MAX_MESSAGE_BYTES,
            kind: AttachmentKind::Text,
            storage_ref: blob_rel("att-0123456789abcdef0123456789abcdef"),
            sha256: "ab".to_string(),
        };
        assert!(check_message_limits(std::slice::from_ref(&sample)).is_ok());
        let mut over = sample.clone();
        over.size_bytes = MAX_MESSAGE_BYTES + 1;
        assert!(check_message_limits(&[over]).is_err());
        let many = vec![sample; MAX_FILES_PER_MESSAGE + 1];
        assert!(check_message_limits(&many).is_err());
    }
}
