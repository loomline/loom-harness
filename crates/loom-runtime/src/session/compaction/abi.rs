//! Extension-contributed compaction handler selection and persistence adapter.

use std::sync::Arc;

use async_trait::async_trait;
use loom_compaction::{CompactionHandler, CompactionRequest, estimate_messages_tokens};
use loom_core::{ContentBlock, LoomError, Message, Role};
use loom_ext::abi::{
    AbiCompactionHandler, AbiCompactionRequest, AbiExecutionScope, COMPACTION_REGISTER,
    ExtensionContributionSet, ExtensionOrigin,
};
use loom_resources::SkillLoadCache;
use loom_session::{EntryId, EntryKind, SessionEntry, SessionStore};

fn origin_trust_rank(origin: &ExtensionOrigin) -> u8 {
    match origin {
        ExtensionOrigin::Builtin => 3,
        ExtensionOrigin::Extension(_)
        | ExtensionOrigin::Package(_)
        | ExtensionOrigin::Custom(_) => 2,
        ExtensionOrigin::ProjectExtension(_)
        | ExtensionOrigin::ProjectPackage(_)
        | ExtensionOrigin::ProjectCustom(_) => 1,
    }
}

/// Select the highest-trust eligible extension compaction handler.
///
/// Rejects untrusted project-scoped origins and, when `effective_grants` is
/// supplied, rejects any extension missing [`COMPACTION_REGISTER`]. On equal
/// trust rank, the last registered entry wins (overlay semantics).
pub(crate) fn select_extension_compaction_handler(
    contributions: &ExtensionContributionSet,
    effective_grants: Option<
        &std::collections::BTreeMap<String, loom_ext_host::GrantedCapabilities>,
    >,
    project_trusted: bool,
) -> Option<Arc<dyn AbiCompactionHandler>> {
    let mut best: Option<(u8, &Arc<dyn AbiCompactionHandler>)> = None;
    for entry in &contributions.entries {
        let Some(handler) = &entry.compaction_handler else {
            continue;
        };
        if entry.origin.is_untrusted_project(project_trusted) {
            continue;
        }
        if let Some(grants) = effective_grants
            && !grants
                .get(&entry.extension_id)
                .is_some_and(|g| g.contains(COMPACTION_REGISTER))
        {
            continue;
        }
        let rank = origin_trust_rank(&entry.origin);
        if best.is_none_or(|(best_rank, _)| rank >= best_rank) {
            best = Some((rank, handler));
        }
    }
    best.map(|(_, handler)| Arc::clone(handler))
}

/// Adapts an extension-contributed [`AbiCompactionHandler`] into
/// [`CompactionHandler`], persisting an `EntryKind::Compaction` entry when the
/// handler produces compacted messages.
pub struct AbiCompactionHandlerAdapter {
    handler: Arc<dyn AbiCompactionHandler>,
    store: Arc<dyn SessionStore>,
    scope_provider: Arc<dyn Fn() -> AbiExecutionScope + Send + Sync>,
    skill_load_cache: Option<Arc<dyn SkillLoadCache>>,
}

impl AbiCompactionHandlerAdapter {
    pub fn new(
        handler: Arc<dyn AbiCompactionHandler>,
        store: Arc<dyn SessionStore>,
        scope_provider: Arc<dyn Fn() -> AbiExecutionScope + Send + Sync>,
    ) -> Self {
        Self {
            handler,
            store,
            scope_provider,
            skill_load_cache: None,
        }
    }

    pub fn with_skill_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.skill_load_cache = Some(cache);
        self
    }
}

const COMPACTION_SUMMARY_PREFIX: &str = "[compaction summary]\n";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExtensionCompactionPersistence {
    summary: String,
    replaces_up_to: EntryId,
    first_kept_entry_id: Option<EntryId>,
}

fn message_matches_kept_entry(compacted: &Message, projected: &Message) -> bool {
    compacted.role == projected.role
        && compacted.content == projected.content
        && compacted.provenance == projected.provenance
        && compacted
            .stop_reason
            .as_ref()
            .is_none_or(|value| projected.stop_reason.as_ref() == Some(value))
        && compacted
            .usage
            .as_ref()
            .is_none_or(|value| projected.usage.as_ref() == Some(value))
        && compacted
            .provider
            .as_ref()
            .is_none_or(|value| projected.provider.as_ref() == Some(value))
        && compacted
            .model
            .as_ref()
            .is_none_or(|value| projected.model.as_ref() == Some(value))
}

fn is_valid_summary_message(message: &Message) -> bool {
    message.role == Role::User
        && message
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text { .. }))
}

fn extract_compaction_summary(messages: &[Message]) -> Result<String, LoomError> {
    let mut parts = Vec::new();
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::Text { text } = block {
                let normalized = if parts.is_empty() {
                    text.strip_prefix(COMPACTION_SUMMARY_PREFIX).unwrap_or(text)
                } else {
                    text.as_str()
                };
                if !normalized.trim().is_empty() {
                    parts.push(normalized);
                }
            }
        }
    }
    if parts.is_empty() {
        return Err(LoomError::session(
            "extension compaction returned an empty or whitespace-only summary",
        ));
    }
    Ok(parts.join("\n\n"))
}

fn validate_kept_suffix_tool_pairing(
    kept_entries: &[(Option<EntryId>, Message)],
) -> Result<(), LoomError> {
    let Some((_, first_kept)) = kept_entries.first() else {
        return Ok(());
    };
    if first_kept.role == Role::Tool {
        return Err(LoomError::session(
            "extension compaction kept suffix starts with a tool result without its matching tool call",
        ));
    }
    let mut introduced_call_ids = std::collections::HashSet::new();
    for (_, message) in kept_entries {
        for block in &message.content {
            if let ContentBlock::ToolResult { tool_call_id, .. } = block
                && !introduced_call_ids.contains(tool_call_id.as_str())
            {
                return Err(LoomError::session(format!(
                    "extension compaction kept suffix contains tool result `{tool_call_id}` without a matching earlier assistant tool call"
                )));
            }
        }
        if message.role == Role::Assistant {
            for block in &message.content {
                if let ContentBlock::ToolCall { id, .. } = block {
                    introduced_call_ids.insert(id.as_str());
                }
            }
        }
    }
    Ok(())
}

fn derive_extension_compaction_persistence(
    projected_entries: &[(Option<EntryId>, Message)],
    path: &[&SessionEntry],
    compacted: &[Message],
) -> Result<Option<ExtensionCompactionPersistence>, LoomError> {
    let Some(last_entry_id) = path.last().map(|entry| entry.id.clone()) else {
        return Ok(None);
    };

    // Returning the exact current projected transcript unchanged (including
    // already-compacted transcripts starting with an unbacked summary or
    // PromptSnapshot-only sessions with an empty projection) is a no-op.
    if compacted.len() == projected_entries.len()
        && compacted
            .iter()
            .zip(projected_entries.iter())
            .all(|(comp, (_, proj))| message_matches_kept_entry(comp, proj))
    {
        return Ok(None);
    }

    if compacted.is_empty() {
        return Err(LoomError::session(
            "extension compaction returned an empty message list",
        ));
    }

    // Match the longest backed suffix of `projected_entries` from the tail of
    // `compacted`, stopping before any unbacked synthetic summary entry.
    let mut kept_len = 0usize;
    while kept_len < compacted.len() && kept_len < projected_entries.len() {
        let comp_idx = compacted.len() - 1 - kept_len;
        let proj_idx = projected_entries.len() - 1 - kept_len;
        let (entry_id, projected_msg) = &projected_entries[proj_idx];
        if entry_id.is_none() || !message_matches_kept_entry(&compacted[comp_idx], projected_msg) {
            break;
        }
        kept_len += 1;
    }

    // A single-message User text summary whose text happens to match the last
    // backed message is a full-replacement summary rather than pure truncation.
    if compacted.len() == 1 && kept_len == 1 && is_valid_summary_message(&compacted[0]) {
        kept_len = 0;
    }

    let summary_prefix = &compacted[..compacted.len() - kept_len];

    if summary_prefix.is_empty() {
        return Err(LoomError::session(
            "extension compaction omitted a summary message before the kept suffix",
        ));
    }

    if summary_prefix
        .iter()
        .any(|msg| !is_valid_summary_message(msg))
    {
        return Err(LoomError::session(
            "extension compaction returned structured or non-user content outside the kept session suffix",
        ));
    }

    let summary = extract_compaction_summary(summary_prefix)?;

    if kept_len == 0 {
        return Ok(Some(ExtensionCompactionPersistence {
            summary,
            replaces_up_to: last_entry_id,
            first_kept_entry_id: None,
        }));
    }

    let first_kept_proj_idx = projected_entries.len() - kept_len;
    if first_kept_proj_idx == 0 {
        return Err(LoomError::session(
            "extension compaction prepended a summary without replacing any session entries",
        ));
    }

    validate_kept_suffix_tool_pairing(&projected_entries[first_kept_proj_idx..])?;

    let first_kept_id = projected_entries[first_kept_proj_idx]
        .0
        .clone()
        .expect("matched kept suffix entry must have a backing EntryId");

    let replaces_up_to = projected_entries[..first_kept_proj_idx]
        .iter()
        .rev()
        .find_map(|(entry_id, _)| entry_id.clone())
        .or_else(|| {
            path.iter().rev().find_map(|entry| match &entry.kind {
                EntryKind::Compaction { replaces_up_to, .. } => Some(replaces_up_to.clone()),
                _ => None,
            })
        })
        .or_else(|| {
            path.iter()
                .position(|entry| entry.id == first_kept_id)
                .and_then(|pos| pos.checked_sub(1).map(|prev| path[prev].id.clone()))
        })
        .unwrap_or_else(|| first_kept_id.clone());

    Ok(Some(ExtensionCompactionPersistence {
        summary,
        replaces_up_to,
        first_kept_entry_id: Some(first_kept_id),
    }))
}

#[async_trait]
impl CompactionHandler for AbiCompactionHandlerAdapter {
    async fn compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let CompactionRequest {
            trigger,
            instructions,
            cancel,
        } = request;
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let scope = (self.scope_provider)();
        let session_id = scope.session_id.clone();
        let session = self.store.load(&session_id)?;
        let expected_leaf = session.leaf.clone();
        let path = session.current_path()?;
        let projected_entries = session.project_entries()?;
        let messages: Vec<Message> = projected_entries
            .iter()
            .map(|(_, message)| message.clone())
            .collect();
        let tokens_before = estimate_messages_tokens(&messages);
        let request = AbiCompactionRequest {
            trigger,
            instructions: instructions.map(str::to_string),
            messages,
        };
        let result = self.handler.compact(request, &scope, cancel).await?;
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let Some(compacted) = result.messages else {
            return Ok(None);
        };
        let Some(plan) =
            derive_extension_compaction_persistence(&projected_entries, &path, &compacted)?
        else {
            return Ok(None);
        };
        let boundary = plan
            .first_kept_entry_id
            .as_deref()
            .unwrap_or(plan.replaces_up_to.as_str())
            .to_string();
        self.store.append_transaction(&session_id, &mut |latest| {
            if cancel.is_cancelled() {
                return Err(LoomError::cancel());
            }
            if latest.leaf != expected_leaf {
                return Err(LoomError::session(
                    "session changed during compaction; retry compaction",
                ));
            }
            let boundary_on_path = latest
                .current_path()?
                .iter()
                .any(|entry| entry.id == boundary);
            if !boundary_on_path {
                return Err(LoomError::session(
                    "compaction boundary is no longer on the session path",
                ));
            }
            Ok(Some(EntryKind::Compaction {
                summary: plan.summary.clone(),
                replaces_up_to: plan.replaces_up_to.clone(),
                tokens_before: Some(tokens_before),
                first_kept_entry_id: plan.first_kept_entry_id.clone(),
            }))
        })?;
        // Once the compaction entry is committed to the session store, always
        // complete cache invalidation and canonical re-projection cleanly even
        // if cancellation arrived after commit.
        if let Some(cache) = &self.skill_load_cache {
            cache.clear();
        }
        let projected = self.store.load(&session_id)?.project()?;
        Ok(Some(projected))
    }
}
