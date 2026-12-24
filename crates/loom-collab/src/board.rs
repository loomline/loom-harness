//! Domain-agnostic multi-agent shared board types, mention parser, and
//! coordinator session pointer helpers.

use std::collections::{BTreeMap, BTreeSet};

use loom_core::{ErrorKind, LoomError};
use loom_session::{EntryKind, Session, SessionEntry, SessionStore};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::validate_safe_id;

/// Custom session-entry namespace holding pointers to external board logs.
///
/// Storing only a pointer entry keeps coordinator compaction, fork, and branch
/// navigation decoupled from high-frequency board appends.
pub const BOARD_POINTER_NAMESPACE: &str = "loom:collab:board";

/// Parsed `@mention` target inside a board post body.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum MentionTarget {
    Member(String),
    Group(String),
    All,
}

impl MentionTarget {
    /// Returns the human-readable mention token (e.g. `"@all"`, `"@reviewers"`).
    pub fn as_token(&self) -> String {
        match self {
            Self::All => "@all".to_string(),
            Self::Group(name) | Self::Member(name) => format!("@{name}"),
        }
    }

    /// Returns the bare target name (`"all"` for [`Self::All`]).
    pub fn name(&self) -> &str {
        match self {
            Self::All => "all",
            Self::Group(name) | Self::Member(name) => name.as_str(),
        }
    }
}

/// Durable message posted to a shared collaboration board.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoardPost {
    pub seq: u64,
    pub post_id: String,
    pub board_id: String,
    pub sender: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recipients: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<MentionTarget>,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<u64>,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

/// Per-member durable read cursor for a board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardReadCursor {
    pub member_id: String,
    pub last_read_seq: u64,
    pub updated_at_ms: u64,
}

/// Query filter applied when listing board posts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl BoardFilter {
    /// Returns whether `post` matches every specified predicate in this filter.
    pub fn matches(&self, post: &BoardPost) -> bool {
        if let Some(after_seq) = self.after_seq
            && post.seq <= after_seq
        {
            return false;
        }
        if let Some(sender) = &self.sender
            && post.sender != *sender
        {
            return false;
        }
        if let Some(recipient) = &self.recipient
            && !post.recipients.iter().any(|r| r == recipient)
        {
            return false;
        }
        if let Some(mention) = &self.mention {
            let needle = mention.strip_prefix('@').unwrap_or(mention.as_str());
            let matched = post.mentions.iter().any(|target| match target {
                MentionTarget::All => needle.eq_ignore_ascii_case("all"),
                MentionTarget::Group(name) | MentionTarget::Member(name) => name == needle,
            });
            if !matched {
                return false;
            }
        }
        if let Some(query) = &self.query {
            let q = query.to_ascii_lowercase();
            let in_body = post.body.to_ascii_lowercase().contains(&q);
            let in_sender = post.sender.to_ascii_lowercase().contains(&q);
            let in_recipients = post
                .recipients
                .iter()
                .any(|r| r.to_ascii_lowercase().contains(&q));
            if !in_body && !in_sender && !in_recipients {
                return false;
            }
        }
        true
    }
}

/// Board posts view annotated with a member's unread divider boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoardPostsView {
    pub posts: Vec<BoardPost>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_from_seq: Option<u64>,
    pub unread_count: usize,
    pub latest_seq: u64,
}

/// Weighted directed mention edge aggregated across a board's posts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardAdjacencyEdge {
    pub from: String,
    pub to: String,
    pub count: usize,
}

/// Lightweight pointer stored once in a coordinator session for discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardPointer {
    pub board_id: String,
    pub scope_id: String,
    pub title: String,
    pub created_at_ms: u64,
}

fn is_mention_preceding_blocker(ch: char) -> bool {
    // Prevent matching local-part@domain email addresses and identifiers.
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '+')
}

fn is_mention_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | '#')
}

/// Parses `@all` and `@<name>` mentions from `body`, preserving first-seen
/// order and deduplicating tokens without matching email addresses.
pub fn parse_mentions(body: &str) -> Vec<MentionTarget> {
    parse_mentions_with_groups(body, &BTreeSet::new())
}

/// Parses `@all`, `@<group>` (when `groups` contains the token), and
/// `@<name>` mentions from `body` without false positives on emails.
pub fn parse_mentions_with_groups(body: &str, groups: &BTreeSet<String>) -> Vec<MentionTarget> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let (_, ch) = chars[i];
        if ch != '@' {
            i += 1;
            continue;
        }
        if i > 0 && is_mention_preceding_blocker(chars[i - 1].1) {
            i += 1;
            continue;
        }
        let start_idx = i + 1;
        if start_idx >= chars.len() {
            break;
        }
        let first = chars[start_idx].1;
        if !(first.is_ascii_alphanumeric() || first == '_') {
            i += 1;
            continue;
        }
        let mut end_idx = start_idx + 1;
        while end_idx < chars.len() && is_mention_char(chars[end_idx].1) {
            end_idx += 1;
        }
        let byte_start = chars[start_idx].0;
        let byte_end = if end_idx < chars.len() {
            chars[end_idx].0
        } else {
            body.len()
        };
        let raw = body[byte_start..byte_end].trim_end_matches(['.', '-']);
        if !raw.is_empty() {
            let target = if raw.eq_ignore_ascii_case("all") {
                MentionTarget::All
            } else if groups.contains(raw) {
                MentionTarget::Group(raw.to_string())
            } else {
                MentionTarget::Member(raw.to_string())
            };
            if seen.insert(target.clone()) {
                out.push(target);
            }
        }
        i = end_idx;
    }
    out
}

/// Records a single metadata pointer entry for `pointer.board_id` in the
/// coordinator session under [`BOARD_POINTER_NAMESPACE`].
///
/// Idempotent per `board_id`: if a matching pointer already exists in the
/// session, returns that existing entry without appending a duplicate.
pub fn record_board_pointer(
    store: &dyn SessionStore,
    coordinator_session_id: &str,
    pointer: &BoardPointer,
) -> Result<SessionEntry, LoomError> {
    validate_safe_id("board_id", &pointer.board_id)?;
    let data = serde_json::to_value(pointer).map_err(|err| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize board pointer: {err}"),
        )
    })?;
    let mut existing: Option<SessionEntry> = None;
    let appended = store.append_transaction(coordinator_session_id, &mut |session| {
        for entry in &session.entries {
            if let EntryKind::Custom {
                namespace: Some(ns),
                data: existing_data,
            } = &entry.kind
                && ns == BOARD_POINTER_NAMESPACE
                && let Ok(parsed) = serde_json::from_value::<BoardPointer>(existing_data.clone())
                && parsed.board_id == pointer.board_id
            {
                existing = Some(entry.clone());
                return Ok(None);
            }
        }
        Ok(Some(EntryKind::Custom {
            namespace: Some(BOARD_POINTER_NAMESPACE.to_string()),
            data: data.clone(),
        }))
    })?;
    if let Some(entry) = appended {
        return Ok(entry);
    }
    existing.ok_or_else(|| {
        LoomError::new(
            ErrorKind::Internal,
            "board pointer transaction produced no entry",
        )
    })
}

/// Finds all [`BoardPointer`] entries recorded in `session` under
/// [`BOARD_POINTER_NAMESPACE`], independent of the active branch leaf.
pub fn find_board_pointers(session: &Session) -> Vec<BoardPointer> {
    let mut pointers = Vec::new();
    for entry in &session.entries {
        if let EntryKind::Custom {
            namespace: Some(ns),
            data,
        } = &entry.kind
            && ns == BOARD_POINTER_NAMESPACE
            && let Ok(pointer) = serde_json::from_value::<BoardPointer>(data.clone())
        {
            pointers.push(pointer);
        }
    }
    pointers
}
