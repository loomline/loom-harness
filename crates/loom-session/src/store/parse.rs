//! Atomic commit-envelope JSONL parsing and crash-tail recovery helpers.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use loom_core::{CommitSeq, LoomError};

use crate::commit::{CommitRecord, DEFAULT_BRANCH_ID, compute_commit_payload_hash};
use crate::entry::{
    CURRENT_SCHEMA_VERSION, EntryId, ParsedLine, SessionEntry, parse_entry_line_at,
};
use crate::session::Session;

/// Parse a commit-enveloped canonical JSONL session log.
///
/// Only entries sealed by a complete, validated [`CommitRecord`] become visible
/// in the returned [`Session`]. Trailing uncommitted entries or a truncated
/// final JSON line are discarded and excluded from `valid_bytes`. Any mid-file
/// corruption, hash mismatch, missing/mismatched `record_ids`, non-monotonic
/// `commit_seq`, unknown `head`, or dangling `parent_id` fails closed.
pub(crate) fn parse_committed_contents(
    id: &str,
    contents: &str,
) -> Result<(Session, usize), LoomError> {
    let mut entries: Vec<SessionEntry> = Vec::new();
    let mut committed_ids: HashSet<EntryId> = HashSet::new();
    let mut branches: BTreeMap<String, Option<EntryId>> = BTreeMap::new();
    let mut commits: Vec<CommitRecord> = Vec::new();
    let mut pending_entries: Vec<SessionEntry> = Vec::new();

    let mut leaf: Option<EntryId> = None;
    let mut branch_id: String = DEFAULT_BRANCH_ID.to_string();
    let mut last_commit_seq = CommitSeq::ZERO;
    let mut writer_epoch = 0u64;
    let mut valid_bytes = 0usize;
    let mut line_number = 0usize;
    let mut rest = contents;

    while !rest.is_empty() {
        line_number += 1;
        let (line, consumed) = match rest.find('\n') {
            Some(pos) => (&rest[..pos], pos + 1),
            None => (rest, rest.len()),
        };
        let unterminated = !rest.ends_with('\n');
        match parse_entry_line_at(line, line_number) {
            Ok(ParsedLine::Entry(entry)) => {
                pending_entries.push(entry);
            }
            Ok(ParsedLine::Leaf(_)) => {
                return Err(LoomError::session(format!(
                    "invalid session record at line {line_number}: bare leaf record is not valid in commit-enveloped log"
                )));
            }
            Ok(ParsedLine::Commit(commit)) => {
                if unterminated && consumed == rest.len() {
                    // Require the newline record terminator before sealing a
                    // commit so a torn write missing its final `\n` stays in
                    // the uncommitted tail and is repaired cleanly.
                    break;
                }
                validate_and_apply_commit(
                    line_number,
                    commit,
                    CommitApplyState {
                        pending_entries: &mut pending_entries,
                        entries: &mut entries,
                        committed_ids: &mut committed_ids,
                        branches: &mut branches,
                        commits: &mut commits,
                        leaf: &mut leaf,
                        branch_id: &mut branch_id,
                        last_commit_seq: &mut last_commit_seq,
                        writer_epoch: &mut writer_epoch,
                    },
                )?;
                valid_bytes += consumed + pending_bytes_between(contents, valid_bytes, rest);
            }
            Err(error) => {
                let truncated_tail =
                    unterminated && consumed == rest.len() && json_is_incomplete(line);
                if !truncated_tail {
                    return Err(error);
                }
                break;
            }
        }
        rest = &rest[consumed..];
    }

    Ok((
        Session {
            id: id.to_string(),
            entries,
            leaf,
            commit_seq: last_commit_seq,
            writer_epoch,
            branch_id,
            branches,
            commits,
        },
        valid_bytes,
    ))
}

fn pending_bytes_between(contents: &str, valid_bytes: usize, rest: &str) -> usize {
    let rest_offset = contents.len() - rest.len();
    rest_offset.saturating_sub(valid_bytes)
}

struct CommitApplyState<'a> {
    pending_entries: &'a mut Vec<SessionEntry>,
    entries: &'a mut Vec<SessionEntry>,
    committed_ids: &'a mut HashSet<EntryId>,
    branches: &'a mut BTreeMap<String, Option<EntryId>>,
    commits: &'a mut Vec<CommitRecord>,
    leaf: &'a mut Option<EntryId>,
    branch_id: &'a mut String,
    last_commit_seq: &'a mut CommitSeq,
    writer_epoch: &'a mut u64,
}

fn validate_and_apply_commit(
    line_number: usize,
    commit: CommitRecord,
    state: CommitApplyState<'_>,
) -> Result<(), LoomError> {
    let CommitApplyState {
        pending_entries,
        entries,
        committed_ids,
        branches,
        commits,
        leaf,
        branch_id,
        last_commit_seq,
        writer_epoch,
    } = state;
    if commit.schema_version > CURRENT_SCHEMA_VERSION {
        return Err(LoomError::session(format!(
            "invalid session record at line {line_number}: unsupported schema version {}",
            commit.schema_version
        )));
    }
    if commit.branch_id.trim().is_empty() {
        return Err(LoomError::session(format!(
            "invalid session record at line {line_number}: commit branch_id must not be empty"
        )));
    }
    if commit.commit_seq <= *last_commit_seq {
        return Err(LoomError::session(format!(
            "invalid session record at line {line_number}: non-monotonic commit_seq {} (previous {})",
            commit.commit_seq, *last_commit_seq
        )));
    }
    if commit.record_ids.len() != pending_entries.len() {
        return Err(LoomError::session(format!(
            "invalid session record at line {line_number}: commit record_ids count {} does not match pending entries {}",
            commit.record_ids.len(),
            pending_entries.len()
        )));
    }
    for (expected_id, entry) in commit.record_ids.iter().zip(pending_entries.iter()) {
        if *expected_id != entry.id {
            return Err(LoomError::session(format!(
                "invalid session record at line {line_number}: commit record_ids mismatch (expected {expected_id}, found {})",
                entry.id
            )));
        }
    }
    let actual_hash = compute_commit_payload_hash(pending_entries);
    if actual_hash != commit.payload_hash {
        return Err(LoomError::session(format!(
            "invalid session record at line {line_number}: payload_hash mismatch (expected {}, found {actual_hash})",
            commit.payload_hash
        )));
    }

    let mut staged_ids: HashSet<EntryId> = HashSet::with_capacity(pending_entries.len());
    for entry in pending_entries.iter() {
        if committed_ids.contains(&entry.id) || !staged_ids.insert(entry.id.clone()) {
            return Err(LoomError::session(format!(
                "invalid session record at line {line_number}: duplicate entry id {}",
                entry.id
            )));
        }
        if let Some(parent_id) = entry.parent_id.as_deref()
            && !committed_ids.contains(parent_id)
            && !staged_ids.contains(parent_id)
        {
            return Err(LoomError::session(format!(
                "invalid session record at line {line_number}: dangling parentId {parent_id}"
            )));
        }
    }

    if let Some(head_id) = commit.head.as_deref()
        && !committed_ids.contains(head_id)
        && !staged_ids.contains(head_id)
    {
        return Err(LoomError::session(format!(
            "invalid session record at line {line_number}: commit head references unknown entry {head_id}"
        )));
    }

    *last_commit_seq = commit.commit_seq;
    if commit.writer_epoch > *writer_epoch {
        *writer_epoch = commit.writer_epoch;
    }
    for entry in pending_entries.drain(..) {
        committed_ids.insert(entry.id.clone());
        entries.push(entry);
    }
    branches.insert(commit.branch_id.clone(), commit.head.clone());
    *branch_id = commit.branch_id.clone();
    *leaf = commit.head.clone();
    commits.push(commit);
    Ok(())
}

/// Read a session file from disk, recovering only an interrupted multi-byte
/// UTF-8 sequence inside the final unterminated line.
pub(crate) fn read_session_contents(id: &str, path: &Path) -> Result<(String, bool), LoomError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(LoomError::session(format!("session not found: {id}")));
        }
        Err(err) => {
            return Err(LoomError::session(format!(
                "failed to read session file {}: {err}",
                path.display()
            )));
        }
    };
    match String::from_utf8(bytes) {
        Ok(contents) => Ok((contents, false)),
        Err(err) => {
            let valid_up_to = err.utf8_error().valid_up_to();
            let bytes = err.into_bytes();
            let tail = &bytes[valid_up_to..];
            if tail.is_empty() || tail.contains(&b'\n') {
                return Err(LoomError::session(format!(
                    "failed to read session file {}: stream did not contain valid UTF-8",
                    path.display()
                )));
            }
            let valid_prefix = &bytes[..valid_up_to];
            let line_start = valid_prefix
                .iter()
                .rposition(|&byte| byte == b'\n')
                .map(|index| index + 1)
                .unwrap_or(0);
            let contents = std::str::from_utf8(&bytes[..line_start]).map_err(|err| {
                LoomError::session(format!(
                    "failed to read session file {}: {err}",
                    path.display()
                ))
            })?;
            Ok((contents.to_string(), true))
        }
    }
}

/// True when `line` is syntactically incomplete because an append was cut off
/// before finishing the JSON object. Complete invalid JSON objects and genuine
/// mid-token syntax errors return `false`.
pub(crate) fn json_is_incomplete(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(_) => false,
        Err(error) if error.is_eof() => true,
        Err(_) => is_valid_json_object_prefix(trimmed),
    }
}

/// Minimal state machine verifying whether `input` is a valid strict prefix of
/// a JSON object (allowing truncation mid-string, mid-escape, mid-number, or
/// mid-literal like `tr`, `fal`, `nu`).
fn is_valid_json_object_prefix(input: &str) -> bool {
    let bytes = input.as_bytes();
    if bytes.first() != Some(&b'{') {
        return false;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Container {
        Object,
        Array,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Expect {
        Value,
        ObjectKeyOrEnd,
        ObjectKey,
        Colon,
        CommaOrEnd,
    }

    let mut stack: Vec<Container> = vec![Container::Object];
    let mut expect = Expect::ObjectKeyOrEnd;
    let mut i = 1usize;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return true;
        }
        let b = bytes[i];
        match expect {
            Expect::ObjectKeyOrEnd | Expect::ObjectKey => {
                if expect == Expect::ObjectKeyOrEnd && b == b'}' {
                    stack.pop();
                    expect = Expect::CommaOrEnd;
                    i += 1;
                } else if b == b'"' {
                    i += 1;
                    match consume_json_string(bytes, &mut i) {
                        JsonStringScan::Complete => expect = Expect::Colon,
                        JsonStringScan::Truncated => return true,
                        JsonStringScan::Invalid => return false,
                    }
                } else {
                    return false;
                }
            }
            Expect::Colon => {
                if b != b':' {
                    return false;
                }
                i += 1;
                expect = Expect::Value;
            }
            Expect::CommaOrEnd => {
                let Some(&top) = stack.last() else {
                    return false;
                };
                if b == b',' {
                    i += 1;
                    expect = match top {
                        Container::Object => Expect::ObjectKey,
                        Container::Array => Expect::Value,
                    };
                } else if (top == Container::Object && b == b'}')
                    || (top == Container::Array && b == b']')
                {
                    stack.pop();
                    i += 1;
                    expect = Expect::CommaOrEnd;
                } else {
                    return false;
                }
            }
            Expect::Value => match b {
                b'{' => {
                    stack.push(Container::Object);
                    i += 1;
                    expect = Expect::ObjectKeyOrEnd;
                }
                b'[' => {
                    stack.push(Container::Array);
                    i += 1;
                    expect = Expect::Value;
                }
                b']' if stack.last() == Some(&Container::Array) => {
                    stack.pop();
                    i += 1;
                    expect = Expect::CommaOrEnd;
                }
                b'"' => {
                    i += 1;
                    match consume_json_string(bytes, &mut i) {
                        JsonStringScan::Complete => expect = Expect::CommaOrEnd,
                        JsonStringScan::Truncated => return true,
                        JsonStringScan::Invalid => return false,
                    }
                }
                b't' => {
                    if !consume_literal_prefix(bytes, &mut i, b"true") {
                        return false;
                    }
                    if i >= bytes.len() {
                        return true;
                    }
                    expect = Expect::CommaOrEnd;
                }
                b'f' => {
                    if !consume_literal_prefix(bytes, &mut i, b"false") {
                        return false;
                    }
                    if i >= bytes.len() {
                        return true;
                    }
                    expect = Expect::CommaOrEnd;
                }
                b'n' => {
                    if !consume_literal_prefix(bytes, &mut i, b"null") {
                        return false;
                    }
                    if i >= bytes.len() {
                        return true;
                    }
                    expect = Expect::CommaOrEnd;
                }
                b'-' | b'0'..=b'9' => {
                    if !consume_number_prefix(bytes, &mut i) {
                        return false;
                    }
                    if i >= bytes.len() {
                        return true;
                    }
                    expect = Expect::CommaOrEnd;
                }
                _ => return false,
            },
        }
    }
    !stack.is_empty()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonStringScan {
    Complete,
    Truncated,
    Invalid,
}

/// Scans a JSON string starting after its opening quote, distinguishing a
/// closing quote, a clean truncation mid-string/escape, and an invalid `\u`
/// escape sequence.
fn consume_json_string(bytes: &[u8], i: &mut usize) -> JsonStringScan {
    while *i < bytes.len() {
        let b = bytes[*i];
        if b == b'"' {
            *i += 1;
            return JsonStringScan::Complete;
        }
        if b == b'\\' {
            *i += 1;
            if *i >= bytes.len() {
                return JsonStringScan::Truncated;
            }
            if bytes[*i] == b'u' {
                *i += 1;
                for _ in 0..4 {
                    if *i >= bytes.len() {
                        return JsonStringScan::Truncated;
                    }
                    if !bytes[*i].is_ascii_hexdigit() {
                        return JsonStringScan::Invalid;
                    }
                    *i += 1;
                }
            } else {
                *i += 1;
            }
        } else {
            *i += 1;
        }
    }
    JsonStringScan::Truncated
}

fn consume_literal_prefix(bytes: &[u8], i: &mut usize, literal: &[u8]) -> bool {
    for &expected in literal {
        if *i >= bytes.len() {
            return true;
        }
        if bytes[*i] != expected {
            return false;
        }
        *i += 1;
    }
    true
}

fn consume_number_prefix(bytes: &[u8], i: &mut usize) -> bool {
    if bytes[*i] == b'-' {
        *i += 1;
        if *i >= bytes.len() {
            return true;
        }
    }
    if bytes[*i] == b'0' {
        *i += 1;
    } else if bytes[*i].is_ascii_digit() {
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
    } else {
        return false;
    }
    if *i < bytes.len() && bytes[*i] == b'.' {
        *i += 1;
        if *i >= bytes.len() {
            return true;
        }
        if !bytes[*i].is_ascii_digit() {
            return false;
        }
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
    }
    if *i < bytes.len() && (bytes[*i] == b'e' || bytes[*i] == b'E') {
        *i += 1;
        if *i >= bytes.len() {
            return true;
        }
        if bytes[*i] == b'+' || bytes[*i] == b'-' {
            *i += 1;
            if *i >= bytes.len() {
                return true;
            }
        }
        if !bytes[*i].is_ascii_digit() {
            return false;
        }
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::is_valid_json_object_prefix;

    #[test]
    fn json_object_prefix_rejects_invalid_unicode_escape_and_allows_truncated_escape() {
        assert!(!is_valid_json_object_prefix(r#"{"a":"\uZZZZ"#));
        assert!(!is_valid_json_object_prefix(r#"{"\uZZZZ":1"#));
        assert!(is_valid_json_object_prefix(r#"{"a":"\u00"#));
        assert!(is_valid_json_object_prefix(r#"{"a":"\"#));
        assert!(is_valid_json_object_prefix(r#"{"a":"\u0041"#));
    }
}
