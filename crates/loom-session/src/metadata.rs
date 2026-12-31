//! Branch-aware session metadata entries and typed name/label/bookmark helpers.
//!
//! Metadata is stored as `SessionMetadata` entries so forks, leaf switches,
//! and reads on other branches inherit metadata from their own active path.
//! `Value::Null` is a removal tombstone for the addressed `(namespace, key)`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use loom_core::{ErrorKind, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::entry::{EntryKind, SessionEntry};
use crate::session::Session;
use crate::store::SessionStore;

/// Reserved metadata namespace owned by the typed session name/label/bookmark
/// helpers. Generic extension metadata cannot write to it.
pub const SESSION_METADATA_NAMESPACE: &str = "session";

const MAX_NAMESPACE_CHARS: usize = 64;
const MAX_KEY_CHARS: usize = 128;
const MAX_NAME_CHARS: usize = 256;
const MAX_LABEL_CHARS: usize = 64;
const MAX_BOOKMARK_LABEL_CHARS: usize = 128;
const SESSION_NAME_KEY: &str = "name";
const LABEL_KEY_PREFIX: &str = "label:";
const BOOKMARK_KEY_PREFIX: &str = "bookmark:";
/// Metadata key prefix for user-assigned entry labels (`entry_label:<entry_id>`).
/// Distinct from [`BOOKMARK_KEY_PREFIX`] so entry labels never modify bookmarks.
pub const ENTRY_LABEL_KEY_PREFIX: &str = "entry_label:";

/// One bookmark on the active branch path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBookmark {
    pub entry_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

fn invalid(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message)
}

fn validate_namespace(namespace: &str) -> Result<(), LoomError> {
    if namespace.is_empty() || namespace.chars().count() > MAX_NAMESPACE_CHARS {
        return Err(invalid(format!(
            "invalid metadata namespace `{namespace}`: must be 1..={MAX_NAMESPACE_CHARS} characters"
        )));
    }
    if !namespace
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
    {
        return Err(invalid(format!(
            "invalid metadata namespace `{namespace}`: allowed characters are ASCII letters, digits, `_`, `.`, `:`, and `-`"
        )));
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), LoomError> {
    if key.is_empty() || key.chars().count() > MAX_KEY_CHARS {
        return Err(invalid(format!(
            "invalid metadata key: must be 1..={MAX_KEY_CHARS} characters"
        )));
    }
    if key.chars().any(char::is_control) {
        return Err(invalid(
            "invalid metadata key: control characters are not allowed",
        ));
    }
    Ok(())
}

fn validate_user_namespace(namespace: &str) -> Result<(), LoomError> {
    validate_namespace(namespace)?;
    if namespace == SESSION_METADATA_NAMESPACE {
        return Err(invalid(format!(
            "metadata namespace `{SESSION_METADATA_NAMESPACE}` is reserved for typed session metadata"
        )));
    }
    Ok(())
}

fn append_metadata(
    store: &dyn SessionStore,
    session_id: &str,
    namespace: &str,
    key: &str,
    value: Value,
) -> Result<SessionEntry, LoomError> {
    store.append(
        session_id,
        EntryKind::SessionMetadata {
            namespace: namespace.to_string(),
            key: key.to_string(),
            value,
        },
    )
}

/// Fold active-path metadata entries into the latest non-tombstone value per
/// `(namespace, key)`.
fn folded_metadata(session: &Session) -> Result<BTreeMap<(String, String), Value>, LoomError> {
    let path = session.current_path()?;
    let mut folded: BTreeMap<(String, String), Value> = BTreeMap::new();
    for entry in path {
        if let EntryKind::SessionMetadata {
            namespace,
            key,
            value,
        } = &entry.kind
        {
            let slot = (namespace.clone(), key.clone());
            if value.is_null() {
                folded.remove(&slot);
            } else {
                folded.insert(slot, value.clone());
            }
        }
    }
    Ok(folded)
}

fn normalize_name(name: &str) -> Result<String, LoomError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(invalid(format!(
            "invalid session name: must be 1..={MAX_NAME_CHARS} non-blank characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_label(label: &str) -> Result<String, LoomError> {
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_LABEL_CHARS {
        return Err(invalid(format!(
            "invalid session label `{label}`: must be 1..={MAX_LABEL_CHARS} non-blank characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid(format!(
            "invalid session label `{label}`: control characters are not allowed"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_bookmark_label(label: Option<&str>) -> Result<Option<String>, LoomError> {
    let Some(label) = label else {
        return Ok(None);
    };
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_BOOKMARK_LABEL_CHARS {
        return Err(invalid(format!(
            "invalid bookmark label `{label}`: must be 1..={MAX_BOOKMARK_LABEL_CHARS} non-blank characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(invalid(format!(
            "invalid bookmark label `{label}`: control characters are not allowed"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

/// Set the session display name (`session`/`name`). The name is trimmed and
/// must be 1..=256 characters.
pub fn set_session_name(
    store: &dyn SessionStore,
    session_id: &str,
    name: &str,
) -> Result<SessionEntry, LoomError> {
    let name = normalize_name(name)?;
    append_metadata(
        store,
        session_id,
        SESSION_METADATA_NAMESPACE,
        SESSION_NAME_KEY,
        Value::String(name),
    )
}

/// Clear the session display name by appending a removal tombstone.
pub fn clear_session_name(
    store: &dyn SessionStore,
    session_id: &str,
) -> Result<SessionEntry, LoomError> {
    append_metadata(
        store,
        session_id,
        SESSION_METADATA_NAMESPACE,
        SESSION_NAME_KEY,
        Value::Null,
    )
}

/// Latest session name on the active branch path.
pub fn session_name(session: &Session) -> Option<String> {
    let folded = folded_metadata(session).ok()?;
    folded
        .get(&(
            SESSION_METADATA_NAMESPACE.to_string(),
            SESSION_NAME_KEY.to_string(),
        ))
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Add a label to the session. Labels are trimmed and must be 1..=64 printable
/// characters.
pub fn add_session_label(
    store: &dyn SessionStore,
    session_id: &str,
    label: &str,
) -> Result<SessionEntry, LoomError> {
    let label = normalize_label(label)?;
    let key = format!("{LABEL_KEY_PREFIX}{label}");
    append_metadata(
        store,
        session_id,
        SESSION_METADATA_NAMESPACE,
        &key,
        Value::String(label),
    )
}

/// Remove a label with a removal tombstone.
pub fn remove_session_label(
    store: &dyn SessionStore,
    session_id: &str,
    label: &str,
) -> Result<SessionEntry, LoomError> {
    let label = normalize_label(label)?;
    let key = format!("{LABEL_KEY_PREFIX}{label}");
    append_metadata(
        store,
        session_id,
        SESSION_METADATA_NAMESPACE,
        &key,
        Value::Null,
    )
}

/// Sorted, unique active labels on the session's current branch path.
pub fn session_labels(session: &Session) -> Vec<String> {
    let Ok(folded) = folded_metadata(session) else {
        return Vec::new();
    };
    let mut labels = BTreeSet::new();
    for ((namespace, key), value) in folded {
        if namespace != SESSION_METADATA_NAMESPACE {
            continue;
        }
        if !key.starts_with(LABEL_KEY_PREFIX) {
            continue;
        }
        if let Some(label) = value.as_str() {
            labels.insert(label.to_string());
        }
    }
    labels.into_iter().collect()
}

/// Bookmark an entry on the current active path. The target must exist on the
/// active path; the optional label is trimmed and must be at most 128
/// characters.
pub fn set_session_bookmark(
    store: &dyn SessionStore,
    session_id: &str,
    entry_id: &str,
    label: Option<&str>,
) -> Result<SessionEntry, LoomError> {
    if entry_id.is_empty() {
        return Err(invalid("bookmark target entry id must not be empty"));
    }
    let label = normalize_bookmark_label(label)?;
    let session = store.load(session_id)?;
    let path = session.current_path()?;
    if !path.iter().any(|entry| entry.id == entry_id) {
        return Err(invalid(format!(
            "bookmark target entry not on active path: {entry_id}"
        )));
    }
    let key = format!("{BOOKMARK_KEY_PREFIX}{entry_id}");
    validate_key(&key)?;
    let value = json!({
        "entry_id": entry_id,
        "label": label,
    });
    append_metadata(store, session_id, SESSION_METADATA_NAMESPACE, &key, value)
}

/// Remove a bookmark with a removal tombstone.
pub fn remove_session_bookmark(
    store: &dyn SessionStore,
    session_id: &str,
    entry_id: &str,
) -> Result<SessionEntry, LoomError> {
    if entry_id.is_empty() {
        return Err(invalid("bookmark target entry id must not be empty"));
    }
    let key = format!("{BOOKMARK_KEY_PREFIX}{entry_id}");
    validate_key(&key)?;
    append_metadata(
        store,
        session_id,
        SESSION_METADATA_NAMESPACE,
        &key,
        Value::Null,
    )
}

/// Active bookmarks on the current branch path whose targets also lie on the
/// path, ordered by the target entry's position on the active path.
pub fn session_bookmarks(session: &Session) -> Vec<SessionBookmark> {
    let Ok(path) = session.current_path() else {
        return Vec::new();
    };
    let positions: HashMap<&str, usize> = path
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.id.as_str(), index))
        .collect();
    let mut latest: BTreeMap<String, Option<String>> = BTreeMap::new();
    for entry in &path {
        let EntryKind::SessionMetadata {
            namespace,
            key,
            value,
        } = &entry.kind
        else {
            continue;
        };
        if namespace != SESSION_METADATA_NAMESPACE {
            continue;
        }
        let Some(entry_id) = key.strip_prefix(BOOKMARK_KEY_PREFIX) else {
            continue;
        };
        if value.is_null() {
            latest.remove(entry_id);
            continue;
        }
        let label = value
            .get("label")
            .and_then(Value::as_str)
            .map(str::to_string);
        latest.insert(entry_id.to_string(), label);
    }
    let mut ordered: Vec<(usize, String, Option<String>)> = latest
        .into_iter()
        .filter_map(|(entry_id, label)| {
            let position = *positions.get(entry_id.as_str())?;
            Some((position, entry_id, label))
        })
        .collect();
    ordered.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    ordered
        .into_iter()
        .map(|(_, entry_id, label)| SessionBookmark { entry_id, label })
        .collect()
}

/// User-assigned entry labels across all branches whose target entries exist
/// in `session`.
///
/// Uses [`ENTRY_LABEL_KEY_PREFIX`], keeping tree entry labels separate from
/// bookmarks. Non-empty strings set the label; `Value::Null` or blank strings
/// clear it.
pub fn session_entry_labels(session: &Session) -> HashMap<String, String> {
    let existing_ids: HashSet<&str> = session
        .entries
        .iter()
        .map(|entry| entry.id.as_str())
        .collect();
    let mut labels = HashMap::new();
    for entry in &session.entries {
        let EntryKind::SessionMetadata {
            namespace,
            key,
            value,
        } = &entry.kind
        else {
            continue;
        };
        if namespace != SESSION_METADATA_NAMESPACE {
            continue;
        }
        let Some(entry_id) = key.strip_prefix(ENTRY_LABEL_KEY_PREFIX) else {
            continue;
        };
        if !existing_ids.contains(entry_id) {
            continue;
        }
        if value.is_null() {
            labels.remove(entry_id);
            continue;
        }
        if let Some(raw) = value.as_str() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                labels.remove(entry_id);
            } else {
                labels.insert(entry_id.to_string(), trimmed.to_string());
            }
        }
    }
    labels
}

/// Write generic extension metadata under `namespace`/`key`. The reserved
/// `session` namespace is rejected.
pub fn set_session_metadata(
    store: &dyn SessionStore,
    session_id: &str,
    namespace: &str,
    key: &str,
    value: Value,
) -> Result<SessionEntry, LoomError> {
    validate_user_namespace(namespace)?;
    validate_key(key)?;
    append_metadata(store, session_id, namespace, key, value)
}

/// Remove generic extension metadata by appending a removal tombstone.
pub fn remove_session_metadata(
    store: &dyn SessionStore,
    session_id: &str,
    namespace: &str,
    key: &str,
) -> Result<SessionEntry, LoomError> {
    validate_user_namespace(namespace)?;
    validate_key(key)?;
    append_metadata(store, session_id, namespace, key, Value::Null)
}

/// Latest non-tombstone metadata values for `namespace` on the active branch,
/// keyed by metadata key.
pub fn session_metadata(session: &Session, namespace: &str) -> BTreeMap<String, Value> {
    let Ok(folded) = folded_metadata(session) else {
        return BTreeMap::new();
    };
    folded
        .into_iter()
        .filter(|((entry_namespace, _), _)| entry_namespace == namespace)
        .map(|((_, key), value)| (key, value))
        .collect()
}

/// Latest non-tombstone metadata value for `(namespace, key)` on the active
/// branch.
pub fn session_metadata_value(session: &Session, namespace: &str, key: &str) -> Option<Value> {
    let folded = folded_metadata(session).ok()?;
    folded
        .get(&(namespace.to_string(), key.to_string()))
        .cloned()
}

/// Sorted namespaces that currently have at least one non-tombstone metadata
/// value on the active branch.
pub fn list_session_metadata_namespaces(session: &Session) -> Vec<String> {
    let Ok(folded) = folded_metadata(session) else {
        return Vec::new();
    };
    folded
        .into_keys()
        .map(|(namespace, _)| namespace)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::SessionEntry;
    use loom_core::Message;

    fn meta_entry(id: &str, parent_id: Option<&str>, key: &str, value: Value) -> SessionEntry {
        SessionEntry::new(
            id,
            parent_id.map(str::to_string),
            EntryKind::SessionMetadata {
                namespace: SESSION_METADATA_NAMESPACE.to_string(),
                key: key.to_string(),
                value,
            },
        )
    }

    #[test]
    fn entry_labels_fold_separately_from_bookmarks_and_ignore_missing_targets() {
        let mut session = Session::empty("s-labels");
        session.entries.push(SessionEntry::new(
            "e1",
            None,
            EntryKind::Message {
                message: Message::user("first"),
            },
        ));
        session.entries.push(SessionEntry::new(
            "e2",
            Some("e1".to_string()),
            EntryKind::Message {
                message: Message::user("off-branch"),
            },
        ));
        session.entries.push(SessionEntry::new(
            "e3",
            Some("e1".to_string()),
            EntryKind::Message {
                message: Message::user("active"),
            },
        ));
        session.leaf = Some("e3".to_string());

        session.entries.push(meta_entry(
            "m1",
            Some("e3"),
            &format!("{BOOKMARK_KEY_PREFIX}e1"),
            json!({ "entry_id": "e1", "label": "saved-bookmark" }),
        ));
        session.entries.push(meta_entry(
            "m2",
            Some("m1"),
            &format!("{ENTRY_LABEL_KEY_PREFIX}e1"),
            json!("  checkpoint  "),
        ));
        session.entries.push(meta_entry(
            "m3",
            Some("m2"),
            &format!("{ENTRY_LABEL_KEY_PREFIX}e2"),
            json!("alt-branch"),
        ));
        session.entries.push(meta_entry(
            "m4",
            Some("m3"),
            &format!("{ENTRY_LABEL_KEY_PREFIX}e3"),
            json!("temp"),
        ));
        session.entries.push(meta_entry(
            "m5",
            Some("m4"),
            &format!("{ENTRY_LABEL_KEY_PREFIX}e3"),
            Value::Null,
        ));
        session.entries.push(meta_entry(
            "m6",
            Some("m5"),
            &format!("{ENTRY_LABEL_KEY_PREFIX}missing"),
            json!("ghost"),
        ));
        session.leaf = Some("m6".to_string());

        let labels = session_entry_labels(&session);
        assert_eq!(labels.get("e1").map(String::as_str), Some("checkpoint"));
        assert_eq!(labels.get("e2").map(String::as_str), Some("alt-branch"));
        assert!(!labels.contains_key("e3"));
        assert!(!labels.contains_key("missing"));

        let bookmarks = session_bookmarks(&session);
        assert_eq!(
            bookmarks,
            vec![SessionBookmark {
                entry_id: "e1".to_string(),
                label: Some("saved-bookmark".to_string()),
            }]
        );
    }
}
