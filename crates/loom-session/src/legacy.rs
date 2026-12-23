//! Minimal offline reader and converter for pre-envelope bare-JSONL logs.

use std::collections::BTreeMap;

use loom_core::{CommitSeq, LoomError};

use crate::commit::{CommitRecord, DEFAULT_BRANCH_ID, DurabilityLevel};
use crate::entry::{EntryId, ParsedLine, SessionEntry, parse_entry_line_at};
use crate::session::Session;

/// Parse a pre-envelope bare-JSONL session log (entries + optional `leaf`
/// records) into an in-memory [`Session`] without requiring commit envelopes.
///
/// Rejects commit-enveloped logs so callers cannot confuse the two formats.
pub fn read_bare_jsonl(id: &str, contents: &str) -> Result<Session, LoomError> {
    let mut entries: Vec<SessionEntry> = Vec::new();
    let mut leaf: Option<EntryId> = None;
    let mut line_number = 0usize;
    let mut rest = contents;

    while !rest.is_empty() {
        line_number += 1;
        let (line, consumed) = match rest.find('\n') {
            Some(pos) => (&rest[..pos], pos + 1),
            None => (rest, rest.len()),
        };
        if !line.trim().is_empty() {
            match parse_entry_line_at(line, line_number)? {
                ParsedLine::Entry(entry) => entries.push(entry),
                ParsedLine::Leaf(record) => {
                    if !entries.iter().any(|entry| entry.id == record.leaf_id) {
                        return Err(LoomError::session(format!(
                            "invalid session record at line {line_number}: leaf references unknown entry {}",
                            record.leaf_id
                        )));
                    }
                    leaf = Some(record.leaf_id);
                }
                ParsedLine::Commit(_) => {
                    return Err(LoomError::session(format!(
                        "invalid bare session record at line {line_number}: unexpected commit envelope"
                    )));
                }
            }
        }
        rest = &rest[consumed..];
    }

    let mut branches = BTreeMap::new();
    if leaf.is_some() {
        branches.insert(DEFAULT_BRANCH_ID.to_string(), leaf.clone());
    }

    Ok(Session {
        id: id.to_string(),
        entries,
        leaf,
        commit_seq: CommitSeq::ZERO,
        writer_epoch: 0,
        branch_id: DEFAULT_BRANCH_ID.to_string(),
        branches,
        commits: Vec::new(),
    })
}

/// Convert a pre-envelope bare-JSONL log into canonical commit-enveloped v2
/// JSONL.
///
/// Entries preceding a `leaf` record are sealed together into one commit whose
/// `head` equals that `leaf` id. Any trailing entries without a `leaf` record
/// are sealed in a final commit preserving the last recorded head.
pub fn convert_bare_jsonl_to_committed(id: &str, contents: &str) -> Result<String, LoomError> {
    let mut seen_ids: Vec<EntryId> = Vec::new();
    let mut pending: Vec<SessionEntry> = Vec::new();
    let mut last_head: Option<EntryId> = None;
    let mut commit_seq = CommitSeq::ZERO;
    let mut out = String::new();
    let mut line_number = 0usize;
    let mut rest = contents;

    let flush_commit = |pending: &mut Vec<SessionEntry>,
                        head: Option<EntryId>,
                        commit_seq: &mut CommitSeq,
                        out: &mut String| {
        *commit_seq = commit_seq.next();
        for entry in pending.iter() {
            out.push_str(&entry.to_json_line());
            out.push('\n');
        }
        let commit = CommitRecord::new(
            *commit_seq,
            0,
            DEFAULT_BRANCH_ID,
            head,
            pending,
            DurabilityLevel::Process,
        );
        out.push_str(&commit.to_json_line());
        out.push('\n');
        pending.clear();
    };

    while !rest.is_empty() {
        line_number += 1;
        let (line, consumed) = match rest.find('\n') {
            Some(pos) => (&rest[..pos], pos + 1),
            None => (rest, rest.len()),
        };
        if !line.trim().is_empty() {
            match parse_entry_line_at(line, line_number)? {
                ParsedLine::Entry(entry) => {
                    if let Some(parent_id) = &entry.parent_id
                        && !seen_ids.iter().any(|existing| existing == parent_id)
                    {
                        return Err(LoomError::session(format!(
                            "invalid session `{id}` record at line {line_number}: dangling parentId {parent_id}"
                        )));
                    }
                    if seen_ids.iter().any(|existing| existing == &entry.id) {
                        return Err(LoomError::session(format!(
                            "invalid session `{id}` record at line {line_number}: duplicate entry id {}",
                            entry.id
                        )));
                    }
                    seen_ids.push(entry.id.clone());
                    pending.push(entry);
                }
                ParsedLine::Leaf(record) => {
                    if !seen_ids.iter().any(|existing| existing == &record.leaf_id) {
                        return Err(LoomError::session(format!(
                            "invalid session `{id}` record at line {line_number}: leaf references unknown entry {}",
                            record.leaf_id
                        )));
                    }
                    last_head = Some(record.leaf_id);
                    flush_commit(&mut pending, last_head.clone(), &mut commit_seq, &mut out);
                }
                ParsedLine::Commit(_) => {
                    return Err(LoomError::session(format!(
                        "invalid bare session `{id}` record at line {line_number}: unexpected commit envelope"
                    )));
                }
            }
        }
        rest = &rest[consumed..];
    }

    if !pending.is_empty() {
        flush_commit(&mut pending, last_head, &mut commit_seq, &mut out);
    }

    Ok(out)
}
