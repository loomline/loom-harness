//! Ephemeral S3 metadata reconciliation and content-digest helpers.

use loom_core::{ContentBlock, EphemeralItemMeta, Message};

use super::epoch::sha256_hex;

/// Compute a stable SHA-256 digest over serialized message content blocks.
pub(crate) fn content_blocks_digest(blocks: &[ContentBlock]) -> String {
    let bytes = serde_json::to_vec(blocks).unwrap_or_default();
    sha256_hex(&bytes)
}

/// Match each message in `ephemeral_tail` against preserved
/// [`EphemeralItemMeta`] entries, returning `(meta, content_unchanged)` per
/// message even if earlier hooks filtered, reordered, edited, or appended to
/// `ephemeral_tail`.
pub(crate) fn reconcile_ephemeral_meta(
    messages: &[Message],
    meta: &[EphemeralItemMeta],
) -> Vec<Option<(EphemeralItemMeta, bool)>> {
    if meta.is_empty() {
        return vec![None; messages.len()];
    }
    let mut used = vec![false; meta.len()];
    let mut matched = vec![None; messages.len()];
    let digests: Vec<String> = messages
        .iter()
        .map(|msg| content_blocks_digest(&msg.content))
        .collect();

    // Pass 1: exact same-index match on `(content_digest, provenance)`.
    if meta.len() == messages.len() {
        for i in 0..messages.len() {
            if meta[i].content_digest == digests[i] && meta[i].provenance == messages[i].provenance
            {
                used[i] = true;
                matched[i] = Some((meta[i].clone(), true));
            }
        }
    }

    // Pass 2: exact `(content_digest, provenance)` match anywhere (handles
    // hooks that filtered or reordered `ephemeral_tail`).
    for i in 0..messages.len() {
        if matched[i].is_some() {
            continue;
        }
        if let Some(meta_idx) = meta.iter().enumerate().position(|(idx, m)| {
            !used[idx] && m.content_digest == digests[i] && m.provenance == messages[i].provenance
        }) {
            used[meta_idx] = true;
            matched[i] = Some((meta[meta_idx].clone(), true));
        }
    }

    // Pass 3: same-index provenance match when a hook edited message content in
    // place (keep priority + dedupe_key, invalidate stale `estimated_tokens`).
    if meta.len() == messages.len() {
        for i in 0..messages.len() {
            if matched[i].is_none() && !used[i] && meta[i].provenance == messages[i].provenance {
                used[i] = true;
                matched[i] = Some((meta[i].clone(), false));
            }
        }
    }

    // Pass 4: when sibling items were added, removed, or dropped by
    // normalization (`meta.len() != messages.len()`), match any remaining
    // message whose provenance uniquely matches a single unused metadata entry
    // (preserving explicit `priority` and `dedupe_key` while invalidating stale
    // `estimated_tokens`).
    for i in 0..messages.len() {
        if matched[i].is_some() {
            continue;
        }
        let Some(prov) = messages[i].provenance.as_ref() else {
            continue;
        };
        let matching_msgs = (0..messages.len())
            .filter(|&j| matched[j].is_none() && messages[j].provenance.as_ref() == Some(prov))
            .count();
        let matching_metas: Vec<usize> = meta
            .iter()
            .enumerate()
            .filter(|(idx, m)| !used[*idx] && m.provenance.as_ref() == Some(prov))
            .map(|(idx, _)| idx)
            .collect();
        if matching_msgs == 1 && matching_metas.len() == 1 {
            let meta_idx = matching_metas[0];
            used[meta_idx] = true;
            matched[i] = Some((meta[meta_idx].clone(), false));
        }
    }

    matched
}
