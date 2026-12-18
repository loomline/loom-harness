//! Branch-aware reads and snapshots for extension session entries.

use std::collections::BTreeMap;

use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};

use crate::entry::{EntryId, EntryKind, ExtensionStateStatus, SessionEntry};
use crate::session::Session;

/// Build the prefixed namespace stored on custom entries owned by an extension.
pub fn extension_namespace(extension: &str, namespace: &str) -> String {
    format!("extension:{extension}:{namespace}")
}

/// Parse an extension-owned custom namespace into `(extension, namespace)`.
/// Both parts must be non-empty; anything without the exact `extension:` prefix
/// is not extension-owned.
pub fn parse_extension_namespace(namespace: &str) -> Option<(&str, &str)> {
    let rest = namespace.strip_prefix("extension:")?;
    let (extension, name) = rest.split_once(':')?;
    if extension.is_empty() || name.is_empty() {
        return None;
    }
    Some((extension, name))
}

/// Latest folded extension state for one `(extension, key)` on the active path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionStateSnapshot {
    pub extension: String,
    pub key: String,
    pub revision: u64,
    pub value: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ExtensionStateStatus>,
}

/// Entry returned by an extension's branch-aware read surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExtensionReadEntry {
    Custom {
        entry_id: EntryId,
        namespace: String,
        data: serde_json::Value,
    },
    State {
        entry_id: EntryId,
        key: String,
        revision: u64,
        value: serde_json::Value,
        status: Option<ExtensionStateStatus>,
    },
}

/// Fold the active branch's `ExtensionState` entries into the latest snapshot
/// per `(extension, key)`. The walk uses the complete log path and is never
/// clipped by compaction boundaries; `revision` is the 1-based position of the
/// entry on the active path. Output is sorted by `(extension, key)`.
pub fn extension_states(session: &Session) -> Result<Vec<ExtensionStateSnapshot>, LoomError> {
    let path = session.current_path()?;
    let mut latest: BTreeMap<(String, String), ExtensionStateSnapshot> = BTreeMap::new();
    for (index, entry) in path.iter().enumerate() {
        if let EntryKind::ExtensionState {
            extension,
            key,
            value,
            status,
        } = &entry.kind
        {
            latest.insert(
                (extension.clone(), key.clone()),
                ExtensionStateSnapshot {
                    extension: extension.clone(),
                    key: key.clone(),
                    revision: revision_for(index),
                    value: value.clone(),
                    status: status.clone(),
                },
            );
        }
    }
    Ok(latest.into_values().collect())
}

/// Read entries owned by `extension` on the complete active branch path.
///
/// Custom entries are owned when their namespace parses as
/// `extension:<owner>:<declared>`; the returned `namespace` is the declared
/// part. `namespace` filters custom entries only; extension state entries are
/// always included. `after` must name an entry on the active path and makes the
/// read incremental, starting strictly after that entry.
pub fn read_extension_entries(
    session: &Session,
    extension: &str,
    namespace: Option<&str>,
    after: Option<&str>,
) -> Result<Vec<ExtensionReadEntry>, LoomError> {
    let path = session.current_path()?;
    let start = match after {
        None => 0,
        Some(after_id) => {
            let position = path
                .iter()
                .position(|entry| entry.id == after_id)
                .ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!("after entry not on active path: {after_id}"),
                    )
                })?;
            position + 1
        }
    };
    let mut out = Vec::new();
    for (index, entry) in path.iter().enumerate().skip(start) {
        match &entry.kind {
            EntryKind::Custom {
                data,
                namespace: Some(custom_namespace),
            } => {
                let Some((owner, declared)) = parse_extension_namespace(custom_namespace) else {
                    continue;
                };
                if owner != extension || namespace.is_some_and(|filter| filter != declared) {
                    continue;
                }
                out.push(ExtensionReadEntry::Custom {
                    entry_id: entry.id.clone(),
                    namespace: declared.to_string(),
                    data: data.clone(),
                });
            }
            EntryKind::ExtensionState {
                extension: owner,
                key,
                value,
                status,
            } if owner == extension => {
                out.push(ExtensionReadEntry::State {
                    entry_id: entry.id.clone(),
                    key: key.clone(),
                    revision: revision_for(index),
                    value: value.clone(),
                    status: status.clone(),
                });
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Find the latest `ExtensionInput` on the active branch matching
/// `(extension, idempotency_key)`, searching from the leaf backwards.
pub fn find_extension_input<'a>(
    session: &'a Session,
    extension: &str,
    idempotency_key: &str,
) -> Result<Option<&'a SessionEntry>, LoomError> {
    let path = session.current_path()?;
    for entry in path.into_iter().rev() {
        if let EntryKind::ExtensionInput {
            extension: owner,
            idempotency_key: key,
            ..
        } = &entry.kind
            && owner == extension
            && key == idempotency_key
        {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

fn revision_for(index: usize) -> u64 {
    index as u64 + 1
}
