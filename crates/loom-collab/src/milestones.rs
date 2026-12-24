//! Versioned named milestone / progress artifact index backed by [`BlobStore`].

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::{ArtifactRef, ErrorKind, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::util::{now_ms, validate_safe_id};

/// Metadata record linking a logical `(scope_id, name, version)` milestone to
/// its content-addressed [`ArtifactRef`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MilestoneArtifactRecord {
    pub id: String,
    pub scope_id: String,
    pub name: String,
    pub kind: String,
    pub blob_ref: ArtifactRef,
    pub version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

/// Object-safe index persisting milestone artifact records per scope.
pub trait MilestoneIndex: Send + Sync {
    /// Atomically assigns the next version for `(record.scope_id, record.name)`
    /// and appends the record.
    fn append(&self, record: MilestoneArtifactRecord)
    -> Result<MilestoneArtifactRecord, LoomError>;

    /// Lists all records stored under `scope_id` in append order.
    fn list_all(&self, scope_id: &str) -> Result<Vec<MilestoneArtifactRecord>, LoomError>;
}

/// In-memory [`MilestoneIndex`] for tests and ephemeral hosts.
#[derive(Default)]
pub struct MemoryMilestoneIndex {
    scopes: Mutex<HashMap<String, Vec<MilestoneArtifactRecord>>>,
}

impl MemoryMilestoneIndex {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MilestoneIndex for MemoryMilestoneIndex {
    fn append(
        &self,
        mut record: MilestoneArtifactRecord,
    ) -> Result<MilestoneArtifactRecord, LoomError> {
        validate_safe_id("scope_id", &record.scope_id)?;
        let mut scopes = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        let records = scopes.entry(record.scope_id.clone()).or_default();
        let next_version = records
            .iter()
            .filter(|existing| existing.name == record.name)
            .map(|existing| existing.version)
            .max()
            .map_or(1, |v| v + 1);
        record.version = next_version;
        if record.id.is_empty() {
            record.id = format!("ms-{}", Uuid::new_v4().simple());
        }
        if record.created_at_ms == 0 {
            record.created_at_ms = now_ms();
        }
        records.push(record.clone());
        Ok(record)
    }

    fn list_all(&self, scope_id: &str) -> Result<Vec<MilestoneArtifactRecord>, LoomError> {
        validate_safe_id("scope_id", scope_id)?;
        let scopes = self.scopes.lock().unwrap_or_else(|e| e.into_inner());
        Ok(scopes.get(scope_id).cloned().unwrap_or_default())
    }
}

/// File-backed [`MilestoneIndex`] storing append-only JSONL records at
/// `<state_dir>/milestones/<scope_id>.jsonl`.
pub struct FileMilestoneIndex {
    milestones_dir: PathBuf,
    lock: Mutex<()>,
}

impl FileMilestoneIndex {
    /// Roots the index under `<state_dir>/milestones`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        Self::for_milestones_dir(state_dir.into().join("milestones"))
    }

    /// Roots the index directly at `milestones_dir`.
    pub fn for_milestones_dir(milestones_dir: impl Into<PathBuf>) -> Self {
        Self {
            milestones_dir: milestones_dir.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn milestones_dir(&self) -> &Path {
        &self.milestones_dir
    }

    fn scope_path(&self, scope_id: &str) -> Result<PathBuf, LoomError> {
        validate_safe_id("scope_id", scope_id)?;
        Ok(self.milestones_dir.join(format!("{scope_id}.jsonl")))
    }

    fn read_all_locked(&self, path: &Path) -> Result<Vec<MilestoneArtifactRecord>, LoomError> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(path).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to read milestone index `{}`: {err}", path.display()),
            )
        })?;
        let mut records = Vec::new();
        for (idx, line) in raw.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let record: MilestoneArtifactRecord = serde_json::from_str(trimmed).map_err(|err| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!(
                        "corrupt milestone record at `{}`:{}: {err}",
                        path.display(),
                        idx + 1
                    ),
                )
            })?;
            records.push(record);
        }
        Ok(records)
    }
}

impl MilestoneIndex for FileMilestoneIndex {
    fn append(
        &self,
        mut record: MilestoneArtifactRecord,
    ) -> Result<MilestoneArtifactRecord, LoomError> {
        let path = self.scope_path(&record.scope_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let existing = self.read_all_locked(&path)?;
        let next_version = existing
            .iter()
            .filter(|item| item.name == record.name)
            .map(|item| item.version)
            .max()
            .map_or(1, |v| v + 1);
        record.version = next_version;
        if record.id.is_empty() {
            record.id = format!("ms-{}", Uuid::new_v4().simple());
        }
        if record.created_at_ms == 0 {
            record.created_at_ms = now_ms();
        }
        fs::create_dir_all(&self.milestones_dir).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to create milestones directory `{}`: {err}",
                    self.milestones_dir.display()
                ),
            )
        })?;
        let mut line = serde_json::to_string(&record).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize milestone record: {err}"),
            )
        })?;
        line.push('\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| {
                LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to open milestone index `{}`: {err}", path.display()),
                )
            })?;
        file.write_all(line.as_bytes()).map_err(|err| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to append milestone index `{}`: {err}",
                    path.display()
                ),
            )
        })?;
        Ok(record)
    }

    fn list_all(&self, scope_id: &str) -> Result<Vec<MilestoneArtifactRecord>, LoomError> {
        let path = self.scope_path(scope_id)?;
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.read_all_locked(&path)
    }
}

/// High-level versioned milestone artifact store combining a [`BlobStore`] and
/// a [`MilestoneIndex`].
pub struct MilestoneArtifactStore {
    blobs: Arc<dyn BlobStore>,
    index: Arc<dyn MilestoneIndex>,
}

impl MilestoneArtifactStore {
    pub fn new(blobs: Arc<dyn BlobStore>, index: Arc<dyn MilestoneIndex>) -> Self {
        Self { blobs, index }
    }

    pub fn blobs(&self) -> &Arc<dyn BlobStore> {
        &self.blobs
    }

    pub fn index(&self) -> &Arc<dyn MilestoneIndex> {
        &self.index
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_text(
        &self,
        scope_id: &str,
        name: impl Into<String>,
        kind: impl Into<String>,
        text: &str,
        author: Option<String>,
        metadata: BTreeMap<String, Value>,
    ) -> Result<MilestoneArtifactRecord, LoomError> {
        self.put_bytes(
            scope_id,
            name,
            kind,
            text.as_bytes().to_vec(),
            author,
            metadata,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_bytes(
        &self,
        scope_id: &str,
        name: impl Into<String>,
        kind: impl Into<String>,
        bytes: Vec<u8>,
        author: Option<String>,
        metadata: BTreeMap<String, Value>,
    ) -> Result<MilestoneArtifactRecord, LoomError> {
        validate_safe_id("scope_id", scope_id)?;
        let name = name.into();
        let kind = kind.into();
        if name.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "milestone artifact name must not be empty",
            ));
        }
        if kind.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "milestone artifact kind must not be empty",
            ));
        }
        let blob_ref = self.blobs.put(bytes).await?;
        self.index.append(MilestoneArtifactRecord {
            id: String::new(),
            scope_id: scope_id.to_string(),
            name,
            kind,
            blob_ref,
            version: 0,
            author,
            created_at_ms: 0,
            metadata,
        })
    }

    pub fn get_latest(
        &self,
        scope_id: &str,
        name: &str,
    ) -> Result<Option<MilestoneArtifactRecord>, LoomError> {
        Ok(self
            .index
            .list_all(scope_id)?
            .into_iter()
            .filter(|record| record.name == name)
            .max_by_key(|record| record.version))
    }

    pub fn get_version(
        &self,
        scope_id: &str,
        name: &str,
        version: u64,
    ) -> Result<Option<MilestoneArtifactRecord>, LoomError> {
        Ok(self
            .index
            .list_all(scope_id)?
            .into_iter()
            .find(|record| record.name == name && record.version == version))
    }

    /// Returns the latest version of every distinct milestone name in `scope_id`,
    /// sorted by `name`.
    pub fn list_latest(&self, scope_id: &str) -> Result<Vec<MilestoneArtifactRecord>, LoomError> {
        let mut latest: BTreeMap<String, MilestoneArtifactRecord> = BTreeMap::new();
        for record in self.index.list_all(scope_id)? {
            let replace = latest
                .get(&record.name)
                .is_none_or(|current| record.version >= current.version);
            if replace {
                latest.insert(record.name.clone(), record);
            }
        }
        Ok(latest.into_values().collect())
    }

    /// Returns all versions for `(scope_id, name)` sorted ascending by `version`.
    pub fn list_history(
        &self,
        scope_id: &str,
        name: &str,
    ) -> Result<Vec<MilestoneArtifactRecord>, LoomError> {
        let mut history: Vec<MilestoneArtifactRecord> = self
            .index
            .list_all(scope_id)?
            .into_iter()
            .filter(|record| record.name == name)
            .collect();
        history.sort_by_key(|record| record.version);
        Ok(history)
    }

    /// Reads the authoritative full blob bytes referenced by `record`.
    pub async fn read_content(
        &self,
        record: &MilestoneArtifactRecord,
    ) -> Result<Vec<u8>, LoomError> {
        let total = self.blobs.len(&record.blob_ref).await?;
        let limit = usize::try_from(total).map_err(|_| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "milestone artifact `{}` exceeds addressable memory size ({total} bytes)",
                    record.id
                ),
            )
        })?;
        self.blobs.read(&record.blob_ref, 0, limit).await
    }
}
