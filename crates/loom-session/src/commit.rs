//! Atomic commit envelope, branch identity, writer leases, and durability levels.

use loom_core::{CommitSeq, canonical_json, sha256_hex};
use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::entry::{CURRENT_SCHEMA_VERSION, EntryId, SessionEntry};

/// Stable identifier for a branch within a session.
pub type BranchId = String;

/// Default branch id used when no explicit branch is supplied.
pub const DEFAULT_BRANCH_ID: &str = "main";

/// Durability guarantee requested for a canonical session commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DurabilityLevel {
    /// Survives process termination (written through the OS page cache).
    #[default]
    Process,
    /// Flushed to stable storage (`sync_data` + directory sync on create/rename).
    PowerLoss,
}

/// Terminal or interrupted status for an invocation lifecycle record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvocationEndStatus {
    Completed,
    Suspended,
    Cancelled,
    Interrupted,
    Error,
}

/// Atomic commit marker sealing zero or more preceding [`SessionEntry`] lines.
///
/// The branch `head` moves inside the commit record so entries and head updates
/// become visible together without a tear window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRecord {
    pub commit_seq: CommitSeq,
    pub writer_epoch: u64,
    pub branch_id: BranchId,
    pub head: Option<EntryId>,
    pub record_ids: Vec<EntryId>,
    pub payload_hash: String,
    pub durability: DurabilityLevel,
    pub schema_version: u32,
}

impl CommitRecord {
    pub fn new(
        commit_seq: CommitSeq,
        writer_epoch: u64,
        branch_id: impl Into<BranchId>,
        head: Option<EntryId>,
        entries: &[SessionEntry],
        durability: DurabilityLevel,
    ) -> Self {
        let record_ids = entries.iter().map(|entry| entry.id.clone()).collect();
        let payload_hash = compute_commit_payload_hash(entries);
        Self {
            commit_seq,
            writer_epoch,
            branch_id: branch_id.into(),
            head,
            record_ids,
            payload_hash,
            durability,
            schema_version: CURRENT_SCHEMA_VERSION,
        }
    }

    /// Compact single-line JSON representation (no trailing newline).
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("commit record is always serializable")
    }
}

impl Serialize for CommitRecord {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("CommitRecord", 9)?;
        state.serialize_field("type", "commit")?;
        state.serialize_field("v", &self.schema_version)?;
        state.serialize_field("commit_seq", &self.commit_seq)?;
        state.serialize_field("writer_epoch", &self.writer_epoch)?;
        state.serialize_field("branch_id", &self.branch_id)?;
        if let Some(head) = &self.head {
            state.serialize_field("head", head)?;
        }
        state.serialize_field("record_ids", &self.record_ids)?;
        state.serialize_field("payload_hash", &self.payload_hash)?;
        state.serialize_field("durability", &self.durability)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for CommitRecord {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawCommitRecord {
            #[serde(rename = "type")]
            kind: String,
            #[serde(rename = "v")]
            schema_version: u32,
            commit_seq: CommitSeq,
            writer_epoch: u64,
            branch_id: BranchId,
            #[serde(default)]
            head: Option<EntryId>,
            record_ids: Vec<EntryId>,
            payload_hash: String,
            durability: DurabilityLevel,
        }

        let raw = RawCommitRecord::deserialize(deserializer)?;
        if raw.kind != "commit" {
            return Err(serde::de::Error::custom(format!(
                "expected record type `commit`, got `{}`",
                raw.kind
            )));
        }
        Ok(Self {
            commit_seq: raw.commit_seq,
            writer_epoch: raw.writer_epoch,
            branch_id: raw.branch_id,
            head: raw.head,
            record_ids: raw.record_ids,
            payload_hash: raw.payload_hash,
            durability: raw.durability,
            schema_version: raw.schema_version,
        })
    }
}

/// Compute the canonical `sha256:<hex>` payload hash for a commit's entries.
///
/// Each entry is converted to canonical JSON (recursively sorted object keys)
/// and joined with `'\n'` so hashes are stable across key orderings.
pub fn compute_commit_payload_hash(entries: &[SessionEntry]) -> String {
    if entries.is_empty() {
        return format!("sha256:{}", sha256_hex(b""));
    }
    let mut buffer = String::new();
    for (index, entry) in entries.iter().enumerate() {
        if index > 0 {
            buffer.push('\n');
        }
        let value = serde_json::to_value(entry).expect("session entry is always serializable");
        buffer.push_str(&canonical_json(&value));
    }
    format!("sha256:{}", sha256_hex(buffer.as_bytes()))
}

/// Exclusive single-writer lease fenced by a monotonic `writer_epoch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterLease {
    pub session_id: String,
    pub writer_epoch: u64,
}

/// Result returned after a commit is durably sealed in the canonical log.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitReceipt {
    pub commit_seq: CommitSeq,
    pub writer_epoch: u64,
    pub branch_id: BranchId,
    pub head: Option<EntryId>,
    pub entries: Vec<SessionEntry>,
}
