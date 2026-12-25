use std::collections::{BTreeMap, HashMap, HashSet};

use loom_core::{
    CommitSeq, ContentBlock, ContextTrust, LoomError, Message, MessageProvenance, Role,
};

use crate::commit::{BranchId, CommitRecord, DEFAULT_BRANCH_ID};
use crate::entry::{
    EntryId, EntryKind, ExtensionContentVisibility, ExtensionInputVisibility, SessionEntry,
    SubagentNotificationKind,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub id: String,
    pub entries: Vec<SessionEntry>,
    pub leaf: Option<EntryId>,
    pub commit_seq: CommitSeq,
    pub writer_epoch: u64,
    pub branch_id: BranchId,
    pub branches: BTreeMap<BranchId, Option<EntryId>>,
    pub commits: Vec<CommitRecord>,
}

impl Session {
    /// Construct an empty session on the default branch with sequence zero.
    pub fn empty(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            entries: Vec::new(),
            leaf: None,
            commit_seq: CommitSeq::ZERO,
            writer_epoch: 0,
            branch_id: DEFAULT_BRANCH_ID.to_string(),
            branches: BTreeMap::new(),
            commits: Vec::new(),
        }
    }

    /// Construct an in-memory session from entries and an optional leaf on the
    /// default branch.
    pub fn from_entries(
        id: impl Into<String>,
        entries: Vec<SessionEntry>,
        leaf: Option<EntryId>,
    ) -> Self {
        let mut branches = BTreeMap::new();
        branches.insert(DEFAULT_BRANCH_ID.to_string(), leaf.clone());
        Self {
            id: id.into(),
            entries,
            leaf,
            commit_seq: CommitSeq::ZERO,
            writer_epoch: 0,
            branch_id: DEFAULT_BRANCH_ID.to_string(),
            branches,
            commits: Vec::new(),
        }
    }
    pub fn get(&self, id: &str) -> Option<&SessionEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    pub fn children(&self, parent_id: Option<&str>) -> Vec<&SessionEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.parent_id.as_deref() == parent_id)
            .collect()
    }

    /// Entries from root to (and including) `leaf`, in order. Errors on unknown leaf or cycle.
    pub fn path(&self, leaf: &str) -> Result<Vec<&SessionEntry>, LoomError> {
        let mut current = self
            .get(leaf)
            .ok_or_else(|| LoomError::session(format!("unknown leaf: {leaf}")))?;
        let mut visited: HashSet<&str> = HashSet::new();
        let mut reversed = Vec::new();
        loop {
            if !visited.insert(current.id.as_str()) {
                return Err(LoomError::session("branch cycle detected"));
            }
            reversed.push(current);
            match current.parent_id.as_deref() {
                None => break,
                Some(parent_id) => match self.get(parent_id) {
                    Some(parent) => current = parent,
                    None => {
                        return Err(LoomError::session(format!("dangling parentId {parent_id}")));
                    }
                },
            }
        }
        reversed.reverse();
        Ok(reversed)
    }

    /// Same as `path`, using `self.leaf`; `Ok(vec![])` when leaf is `None`.
    pub fn current_path(&self) -> Result<Vec<&SessionEntry>, LoomError> {
        match self.leaf.as_deref() {
            None => Ok(Vec::new()),
            Some(leaf) => self.path(leaf),
        }
    }

    /// Project the transcript for the current leaf.
    pub fn project(&self) -> Result<Vec<Message>, LoomError> {
        let path = self.current_path()?;
        project_messages(&path)
    }

    /// Project the transcript for the current leaf, pairing each message with
    /// its backing entry id. The synthetic compaction summary has no entry id.
    pub fn project_entries(&self) -> Result<Vec<(Option<EntryId>, Message)>, LoomError> {
        let path = self.current_path()?;
        effective_messages(&path)
    }

    /// Project the transcript for an explicit leaf.
    pub fn project_at(&self, leaf: &str) -> Result<Vec<Message>, LoomError> {
        let path = self.path(leaf)?;
        project_messages(&path)
    }

    /// Project the client-visible transcript for the current leaf, omitting
    /// `model_only` extension inputs while keeping compaction rules unchanged.
    pub fn project_client(&self) -> Result<Vec<Message>, LoomError> {
        let path = self.current_path()?;
        project_client_messages(&path)
    }

    /// Client-visible projection paired with backing entry ids.
    pub fn project_client_entries(&self) -> Result<Vec<(Option<EntryId>, Message)>, LoomError> {
        let path = self.current_path()?;
        client_effective_messages(&path)
    }

    /// Client-visible projection for an explicit leaf.
    pub fn project_client_at(&self, leaf: &str) -> Result<Vec<Message>, LoomError> {
        let path = self.path(leaf)?;
        project_client_messages(&path)
    }
}

/// Whether an entry appears in client-visible history. `model_only` extension
/// inputs and extension content are hidden, as is host-only session metadata;
/// all other entries retain existing behavior.
pub fn is_client_visible_entry(entry: &SessionEntry) -> bool {
    !matches!(
        &entry.kind,
        EntryKind::ExtensionInput {
            visibility: ExtensionInputVisibility::ModelOnly,
            ..
        } | EntryKind::ExtensionContent {
            visibility: ExtensionContentVisibility::ModelOnly,
            ..
        } | EntryKind::CustomMessage { display: false, .. }
            | EntryKind::SessionMetadata { .. }
            | EntryKind::InvocationStarted { .. }
            | EntryKind::InvocationEnded { .. }
            | EntryKind::OperationIntent { .. }
            | EntryKind::OperationOutcome { .. }
            | EntryKind::SuspensionRecord { .. }
            | EntryKind::SuspensionResolved { .. }
            | EntryKind::StateDelta { .. }
            | EntryKind::BranchCreated { .. }
            | EntryKind::BranchHead { .. }
            | EntryKind::SecurityErasure { .. }
    )
}

/// Validate path linkage and return entries in root->leaf order.
///
/// The slice is expected to be one contiguous path but may arrive in any order,
/// so the walk starts at the unique unreferenced leaf and verifies every entry
/// was visited; cycles, dangling parents, and detached entries are errors.
fn validated_path<'a>(path: &[&'a SessionEntry]) -> Result<Vec<&'a SessionEntry>, LoomError> {
    if path.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_id: HashMap<&str, &'a SessionEntry> = HashMap::with_capacity(path.len());
    for entry in path {
        if by_id.insert(entry.id.as_str(), *entry).is_some() {
            return Err(LoomError::session("branch cycle detected"));
        }
    }
    let parent_ids: HashSet<&str> = path
        .iter()
        .filter_map(|entry| entry.parent_id.as_deref())
        .collect();
    let mut leaves = path
        .iter()
        .filter(|entry| !parent_ids.contains(entry.id.as_str()));
    let Some(leaf) = leaves.next().copied() else {
        return Err(LoomError::session("branch cycle detected"));
    };
    if leaves.next().is_some() {
        return Err(LoomError::session("path does not form a single chain"));
    }
    let mut visited: HashSet<&str> = HashSet::with_capacity(path.len());
    let mut reversed = Vec::with_capacity(path.len());
    let mut current = leaf;
    loop {
        if !visited.insert(current.id.as_str()) {
            return Err(LoomError::session("branch cycle detected"));
        }
        reversed.push(current);
        match current.parent_id.as_deref() {
            None => break,
            Some(parent_id) => match by_id.get(parent_id) {
                Some(parent) => current = *parent,
                None => {
                    return Err(LoomError::session(format!("dangling parentId {parent_id}")));
                }
            },
        }
    }
    if visited.len() != by_id.len() {
        return Err(LoomError::session("path does not form a single chain"));
    }
    reversed.reverse();
    Ok(reversed)
}

/// Project a single entry into its transcript message, if it contributes one.
/// System messages are skipped defensively; v2 assembles prompts request-time.
pub(crate) fn project_entry(entry: &SessionEntry) -> Option<Message> {
    match &entry.kind {
        EntryKind::Message { message } => {
            if message.role == Role::System {
                None
            } else {
                Some(message.clone())
            }
        }
        EntryKind::BranchSummary { summary, .. } => {
            Some(Message::user(format!("[branch summary]\n{summary}")))
        }
        EntryKind::SubagentNotification {
            child_session_id,
            kind,
            text,
            definition,
            ..
        } => Some(Message::user(subagent_notification_message(
            *kind,
            child_session_id,
            definition.as_deref(),
            text,
        ))),
        EntryKind::ExtensionInput {
            extension,
            source,
            message,
            ..
        } => {
            let mut message = message.clone();
            if message.provenance.is_none() {
                let source = if source.is_empty() {
                    format!("extension:{extension}")
                } else {
                    source.clone()
                };
                message.provenance = Some(MessageProvenance {
                    source,
                    trust: ContextTrust::Untrusted,
                    kind: "extension_input".to_string(),
                });
            }
            Some(message)
        }
        EntryKind::ExtensionContent {
            visibility,
            provenance,
            content,
            ..
        } => match visibility {
            ExtensionContentVisibility::UserOnly => None,
            ExtensionContentVisibility::ModelOnly | ExtensionContentVisibility::Both => {
                Some(Message::new(Role::User, content.clone()).with_provenance(provenance.clone()))
            }
        },
        EntryKind::CustomMessage {
            custom_type,
            content,
            ..
        } => Some(
            Message::new(Role::User, custom_message_content_blocks(content)).with_provenance(
                MessageProvenance {
                    source: format!("boundary:{custom_type}"),
                    trust: ContextTrust::Untrusted,
                    kind: "custom_message".to_string(),
                },
            ),
        ),
        EntryKind::TaskNotification {
            task_id,
            kind,
            text,
            ..
        } => Some(
            Message::user(task_notification_message(kind, task_id, text)).with_provenance(
                MessageProvenance {
                    source: format!("task:{task_id}"),
                    trust: ContextTrust::Untrusted,
                    kind: "task_notification".to_string(),
                },
            ),
        ),
        _ => None,
    }
}

fn custom_message_content_blocks(content: &serde_json::Value) -> Vec<ContentBlock> {
    match content {
        serde_json::Value::String(text) => vec![ContentBlock::text(text.clone())],
        serde_json::Value::Array(_) => serde_json::from_value::<Vec<ContentBlock>>(content.clone())
            .unwrap_or_else(|_| vec![ContentBlock::text(content.to_string())]),
        other => vec![ContentBlock::text(other.to_string())],
    }
}

/// Client projection for a single entry. Mirrors [`project_entry`] but swaps
/// extension content visibility: `model_only` content is hidden and
/// `user_only` content is shown to clients.
fn project_entry_for_client(entry: &SessionEntry) -> Option<Message> {
    match &entry.kind {
        EntryKind::ExtensionContent {
            visibility: ExtensionContentVisibility::ModelOnly,
            ..
        }
        | EntryKind::CustomMessage { display: false, .. } => None,
        EntryKind::ExtensionContent {
            visibility: ExtensionContentVisibility::UserOnly | ExtensionContentVisibility::Both,
            provenance,
            content,
            ..
        } => Some(Message::new(Role::User, content.clone()).with_provenance(provenance.clone())),
        EntryKind::ExtensionInput {
            visibility: ExtensionInputVisibility::ModelOnly,
            ..
        } => None,
        _ => project_entry(entry),
    }
}

/// Render a subagent notification entry as the fixed user-role framing seen by
/// the model. The header prefix intentionally differs from compaction/branch
/// summary markers so synthetic-summary handling does not treat it as one.
/// A blank line always separates the trimmed header lines from the verbatim
/// body so body text that starts with `child:` or `definition:` stays
/// unambiguous.
pub fn subagent_notification_message(
    kind: SubagentNotificationKind,
    child_session_id: &str,
    definition: Option<&str>,
    text: &str,
) -> String {
    let mut lines = vec![format!("[subagent notification: {}]", kind.as_str())];
    let child_session_id = child_session_id.trim();
    if !child_session_id.is_empty() {
        lines.push(format!("child: {child_session_id}"));
    }
    if let Some(definition) = definition.map(str::trim).filter(|name| !name.is_empty()) {
        lines.push(format!("definition: {definition}"));
    }
    lines.push(String::new());
    lines.push(text.to_string());
    lines.join("\n")
}

/// True for the synthetic user-role framing produced by a subagent
/// notification entry, using the same detection rule across hosts and UIs.
pub fn is_subagent_notification_message(message: &Message) -> bool {
    if message.role != Role::User {
        return false;
    }
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .is_some_and(|text| text.starts_with("[subagent notification: "))
}

/// Render a background task notification entry as the fixed user-role framing
/// seen by the model. The blank line separates header lines from the body.
pub fn task_notification_message(kind: &str, task_id: &str, text: &str) -> String {
    format!("[task notification: {kind}]\ntask: {task_id}\n\n{text}")
}

/// True for the synthetic user-role framing produced by a background task
/// notification entry, using the same detection rule across hosts and UIs.
pub fn is_task_notification_message(message: &Message) -> bool {
    if message.role != Role::User {
        return false;
    }
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .is_some_and(|text| text.starts_with("[task notification: "))
}

/// True for synthetic user-role messages inserted by compaction or branch
/// summaries. They are transcript context, not user-initiated turn boundaries.
pub(crate) fn is_synthetic_summary_message(message: &Message) -> bool {
    if message.role != Role::User {
        return false;
    }
    message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .is_some_and(|text| {
            text.starts_with("[compaction summary]\n") || text.starts_with("[branch summary]\n")
        })
}

/// Effective projection messages paired with their backing entry id (if any).
///
/// A synthetic compaction summary message has no backing entry id (`None`).
pub(crate) fn effective_messages(
    path: &[&SessionEntry],
) -> Result<Vec<(Option<EntryId>, Message)>, LoomError> {
    effective_messages_with(path, project_entry)
}

fn effective_messages_with(
    path: &[&SessionEntry],
    project: fn(&SessionEntry) -> Option<Message>,
) -> Result<Vec<(Option<EntryId>, Message)>, LoomError> {
    let ordered = validated_path(path)?;

    // Find the last compaction entry on the path. v2 boundaries use
    // `first_kept_entry_id` (inclusive); legacy v1 entries use
    // `replaces_up_to` (exclusive).
    let mut compaction: Option<(EntryId, bool, String)> = None;
    for entry in &ordered {
        if let EntryKind::Compaction {
            summary,
            replaces_up_to,
            first_kept_entry_id,
            ..
        } = &entry.kind
        {
            match first_kept_entry_id {
                Some(first_kept) => {
                    compaction = Some((first_kept.clone(), true, summary.clone()));
                }
                None => {
                    compaction = Some((replaces_up_to.clone(), false, summary.clone()));
                }
            }
        }
    }

    let (keep_from, summary) = match compaction {
        Some((boundary_id, inclusive, summary)) => {
            let pos = ordered
                .iter()
                .position(|entry| entry.id == boundary_id)
                .ok_or_else(|| {
                    LoomError::session(format!("compaction boundary {boundary_id} not on path"))
                })?;
            let keep_from = if inclusive { pos } else { pos + 1 };
            (Some(keep_from), Some(summary))
        }
        None => (None, None),
    };

    let mut out = Vec::new();

    if let Some(summary) = summary {
        out.push((
            None,
            Message::user(format!("[compaction summary]\n{summary}")),
        ));
    }

    for (idx, entry) in ordered.iter().enumerate() {
        if keep_from.is_some_and(|start| idx < start) {
            continue;
        }
        if let Some(message) = project(entry) {
            out.push((Some(entry.id.clone()), message));
        }
    }

    Ok(out)
}

/// Apply message selection + compaction over a root->leaf path.
pub fn project_messages(path: &[&SessionEntry]) -> Result<Vec<Message>, LoomError> {
    Ok(effective_messages(path)?
        .into_iter()
        .map(|(_, message)| message)
        .collect())
}

fn client_effective_messages(
    path: &[&SessionEntry],
) -> Result<Vec<(Option<EntryId>, Message)>, LoomError> {
    effective_messages_with(path, project_entry_for_client)
}

fn project_client_messages(path: &[&SessionEntry]) -> Result<Vec<Message>, LoomError> {
    Ok(client_effective_messages(path)?
        .into_iter()
        .map(|(_, message)| message)
        .collect())
}
