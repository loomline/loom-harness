//! Entry-aligned microcompact override capture and replay helpers.
//!
//! Frozen overrides are keyed by stable `(entry_id, block_path)` identity
//! (`FrozenOverrideKey`) rather than raw `tool_call_id` so two distinct
//! `ToolResult` entries reusing the same `tool_call_id` never clobber each
//! other's body or recovery handle.

use std::collections::HashMap;
use std::sync::Mutex;

use loom_core::{ContentBlock, Message};
use loom_session::{EntryId, EntryKind, SessionStore};

use super::ledger::{CompactedView, FrozenOverrideKey};

pub(crate) struct SessionAnchors {
    pub(crate) leaf_id: Option<EntryId>,
    pub(crate) path_ids: Vec<EntryId>,
    pub(crate) latest_compaction_id: Option<EntryId>,
    pub(crate) effective_entries: Vec<(Option<EntryId>, Message)>,
}

pub(crate) fn inspect_session_anchors(
    store: Option<&dyn SessionStore>,
    session_id: &Mutex<String>,
) -> SessionAnchors {
    let empty = || SessionAnchors {
        leaf_id: None,
        path_ids: Vec::new(),
        latest_compaction_id: None,
        effective_entries: Vec::new(),
    };
    let Some(store) = store else {
        return empty();
    };
    let session_id = session_id.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let Ok(session) = store.load(&session_id) else {
        return empty();
    };
    let Ok(path) = session.current_path() else {
        return SessionAnchors {
            leaf_id: session.leaf,
            path_ids: Vec::new(),
            latest_compaction_id: None,
            effective_entries: Vec::new(),
        };
    };
    let path_ids: Vec<EntryId> = path.iter().map(|entry| entry.id.clone()).collect();
    let latest_compaction_id = path
        .iter()
        .rev()
        .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
        .map(|entry| entry.id.clone());
    let effective_entries = session.project_entries().unwrap_or_default();
    SessionAnchors {
        leaf_id: session.leaf,
        path_ids,
        latest_compaction_id,
        effective_entries,
    }
}

/// Align each message in `messages` with its backing canonical [`EntryId`] from
/// `Session::project_entries()`, matching forward in chronological order so
/// repeated or identical messages resolve to their own distinct entry IDs.
pub(crate) fn align_message_entry_ids(
    messages: &[Message],
    effective_entries: &[(Option<EntryId>, Message)],
) -> Vec<Option<EntryId>> {
    let mut aligned = Vec::with_capacity(messages.len());
    let mut cursor = 0usize;
    for msg in messages {
        if cursor < effective_entries.len() && effective_entries[cursor].1 == *msg {
            aligned.push(effective_entries[cursor].0.clone());
            cursor += 1;
            continue;
        }
        if let Some(rel) = effective_entries[cursor..]
            .iter()
            .position(|(_, candidate)| candidate == msg)
        {
            let matched = cursor + rel;
            aligned.push(effective_entries[matched].0.clone());
            cursor = matched + 1;
        } else {
            aligned.push(None);
        }
    }
    aligned
}

fn override_key_for(entry_id: Option<&EntryId>, msg_idx: usize, path: &str) -> FrozenOverrideKey {
    match entry_id {
        Some(id) if !id.trim().is_empty() => FrozenOverrideKey::for_entry(id.trim(), path),
        _ => FrozenOverrideKey::for_message_index(msg_idx, path),
    }
}

fn capture_block_overrides(
    entry_id: Option<&EntryId>,
    msg_idx: usize,
    prefix: &str,
    canonical: &[ContentBlock],
    compacted: &[ContentBlock],
    out: &mut HashMap<FrozenOverrideKey, CompactedView>,
) {
    for (blk_idx, (orig, comp)) in canonical.iter().zip(compacted.iter()).enumerate() {
        if let (
            ContentBlock::ToolResult {
                content: orig_content,
                ..
            },
            ContentBlock::ToolResult {
                content: comp_content,
                ..
            },
        ) = (orig, comp)
        {
            let path = if prefix.is_empty() {
                blk_idx.to_string()
            } else {
                format!("{prefix}.{blk_idx}")
            };
            if orig_content != comp_content {
                let key = override_key_for(entry_id, msg_idx, &path);
                out.insert(
                    key,
                    CompactedView {
                        content: comp_content.clone(),
                    },
                );
            } else {
                capture_block_overrides(entry_id, msg_idx, &path, orig_content, comp_content, out);
            }
        }
    }
}

pub(crate) fn capture_microcompact_overrides(
    canonical: &[Message],
    compacted: &[Message],
    entry_ids: &[Option<EntryId>],
) -> HashMap<FrozenOverrideKey, CompactedView> {
    let mut overrides = HashMap::new();
    for (msg_idx, (orig, comp)) in canonical.iter().zip(compacted.iter()).enumerate() {
        let entry_id = entry_ids.get(msg_idx).and_then(Option::as_ref);
        capture_block_overrides(
            entry_id,
            msg_idx,
            "",
            &orig.content,
            &comp.content,
            &mut overrides,
        );
    }
    overrides
}

fn apply_block_overrides(
    entry_id: Option<&EntryId>,
    msg_idx: usize,
    prefix: &str,
    blocks: &mut [ContentBlock],
    overrides: &HashMap<FrozenOverrideKey, CompactedView>,
) -> usize {
    let mut applied = 0usize;
    for (blk_idx, block) in blocks.iter_mut().enumerate() {
        if let ContentBlock::ToolResult { content, .. } = block {
            let path = if prefix.is_empty() {
                blk_idx.to_string()
            } else {
                format!("{prefix}.{blk_idx}")
            };
            let key = override_key_for(entry_id, msg_idx, &path);
            if let Some(view) = overrides.get(&key) {
                *content = view.content.clone();
                applied += 1;
            } else {
                applied += apply_block_overrides(entry_id, msg_idx, &path, content, overrides);
            }
        }
    }
    applied
}

pub(crate) fn apply_frozen_overrides(
    messages: &mut [Message],
    overrides: &HashMap<FrozenOverrideKey, CompactedView>,
    entry_ids: &[Option<EntryId>],
) -> usize {
    if overrides.is_empty() {
        return 0;
    }
    let mut applied = 0usize;
    for (msg_idx, message) in messages.iter_mut().enumerate() {
        let entry_id = entry_ids.get(msg_idx).and_then(Option::as_ref);
        applied += apply_block_overrides(entry_id, msg_idx, "", &mut message.content, overrides);
    }
    applied
}
