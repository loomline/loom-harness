//! Subagent notification parsing and child-session lookup in transcripts.
//!
//! The server projects subagent notifications as user-role messages framed
//! with a `[subagent notification: <kind>]` first line. They arrive both in
//! snapshots/history and as live `message_end` events; parsing lives here so
//! every reconstruction path produces the same notification cell and the side
//! panel can find the latest child session without scanning rendered rows.

use loom_core::{ContentBlock, Message, Role};
use loom_protocol::SnapshotMessage;

use super::{CellKind, Transcript};

pub(super) const NOTIFICATION_PREFIX: &str = "[subagent notification: ";
const CHILD_PREFIX: &str = "child: ";
const DEFINITION_PREFIX: &str = "definition: ";

/// Whether `message` is a user message whose first text block carries the
/// subagent notification framing.
pub(crate) fn is_subagent_notification_message(message: &Message) -> bool {
    if message.role != Role::User {
        return false;
    }
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.starts_with(NOTIFICATION_PREFIX)),
            _ => None,
        })
        .unwrap_or(false)
}

pub(super) fn parse_notification(text: &str) -> Option<CellKind> {
    let rest = text.strip_prefix(NOTIFICATION_PREFIX)?;
    let (header, after_header) = match rest.split_once('\n') {
        Some((header, after)) => (header, Some(after)),
        None => (rest, None),
    };
    let Some(kind) = header.strip_suffix(']') else {
        // Malformed header: keep the remaining text as the body instead of
        // dropping it.
        return Some(CellKind::SubagentNotification {
            kind: header.trim().to_string(),
            child_session_id: None,
            definition: None,
            text: after_header.unwrap_or("").to_string(),
        });
    };
    let kind = kind.trim().to_string();
    let after = after_header.unwrap_or("");
    let (child_session_id, definition, body) =
        parse_canonical_headers(after).unwrap_or_else(|| parse_legacy_headers(after));
    Some(CellKind::SubagentNotification {
        kind,
        child_session_id,
        definition,
        text: body.to_string(),
    })
}

/// Parses the canonical frame layout: optional `child:` line, optional
/// `definition:` line, an empty separator line, then body verbatim. Header
/// values may contain interior whitespace (trimmed, non-empty).
fn parse_canonical_headers(after: &str) -> Option<(Option<String>, Option<String>, &str)> {
    let mut cursor = HeaderCursor::new(after);
    let mut child_session_id = None;
    let mut definition = None;
    if let Some(line) = cursor.peek_line()
        && let Some(value) = header_value(line, CHILD_PREFIX)
    {
        cursor.take_line();
        child_session_id = Some(value);
    }
    if let Some(line) = cursor.peek_line()
        && let Some(value) = header_value(line, DEFINITION_PREFIX)
    {
        cursor.take_line();
        definition = Some(value);
    }
    let blank = cursor.peek_line()?;
    if !blank.trim().is_empty() {
        return None;
    }
    cursor.take_line();
    Some((child_session_id, definition, cursor.remainder()))
}

/// Best-effort parsing for legacy frames without the blank-line separator.
/// Only canonical header positions are consumed, and legacy header values
/// stay single tokens (except definitions after a child when a body line
/// follows) so ordinary body prose is not mistaken for metadata.
fn parse_legacy_headers(after: &str) -> (Option<String>, Option<String>, &str) {
    let (first, rest) = split_line(after);
    let Some(child) =
        header_value(first, CHILD_PREFIX).filter(|value| !value.chars().any(char::is_whitespace))
    else {
        return (None, None, after);
    };
    let Some(rest) = rest.filter(|rest| !rest.is_empty()) else {
        // A single header-like line is treated as a bare frame's body.
        return (None, None, after);
    };
    let (second, body) = split_line(rest);
    if let Some(definition) = header_value(second, DEFINITION_PREFIX)
        && body.is_some_and(|body| !body.is_empty())
    {
        return (Some(child), Some(definition), body.unwrap_or(""));
    }
    (Some(child), None, rest)
}

fn split_line(text: &str) -> (&str, Option<&str>) {
    match text.split_once('\n') {
        Some((line, rest)) => (line, Some(rest)),
        None => (text, None),
    }
}

fn header_value(line: &str, prefix: &str) -> Option<String> {
    let value = line.strip_prefix(prefix)?.trim();
    if value.is_empty() {
        return None;
    }
    Some(value.to_string())
}

struct HeaderCursor<'a> {
    rest: Option<&'a str>,
}

impl<'a> HeaderCursor<'a> {
    fn new(text: &'a str) -> Self {
        Self { rest: Some(text) }
    }

    fn peek_line(&self) -> Option<&'a str> {
        self.rest.map(|text| split_line(text).0)
    }

    fn take_line(&mut self) -> Option<&'a str> {
        let text = self.rest?;
        let (line, rest) = split_line(text);
        self.rest = rest;
        Some(line)
    }

    fn remainder(&self) -> &'a str {
        self.rest.unwrap_or("")
    }
}

/// Latest child session referenced by a registered tool renderer or a
/// notification.
///
/// The scan walks cells in reverse so the most recently appended notification
/// or tool output wins. Tool outputs are offered to the renderer registered for
/// the tool name; unregistered tools contribute no child session id.
pub(super) fn latest_child_session_id(transcript: &Transcript) -> Option<String> {
    for cell in transcript.cells().iter().rev() {
        match cell.kind() {
            CellKind::SubagentNotification {
                child_session_id, ..
            } => {
                if let Some(id) = child_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    return Some(id.to_string());
                }
            }
            CellKind::Tool { name, output, .. } => {
                if let Some(id) = transcript
                    .tool_renderers()
                    .subagent_session_id(name, output)
                {
                    return Some(id);
                }
            }
            _ => {}
        }
    }
    None
}

impl Transcript {
    /// Reconstruct a transcript from a page of snapshot messages.
    ///
    /// Used by the read-only subagent side panel, which receives
    /// `session/history` pages instead of a full session snapshot.
    pub fn from_snapshot_messages(messages: &[SnapshotMessage]) -> Self {
        let mut transcript = Self::new();
        for entry in messages {
            transcript.push_snapshot_message(&entry.message);
        }
        transcript.generation = transcript.generation.wrapping_add(1);
        transcript
    }

    /// Most recent child session id referenced in this transcript.
    ///
    /// Notification cells contribute their `child:` field; tool cells query
    /// the renderer registered for their tool name. Returns `None` when no
    /// reference appears.
    pub fn latest_subagent_session_id(&self) -> Option<String> {
        latest_child_session_id(self)
    }
}
