use loom_core::{LoomError, PromptSection, SystemPrompt};

use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::session::Session;
use crate::store::SessionStore;

#[derive(Debug, Clone, PartialEq)]
pub struct PromptSnapshotRecord {
    pub entry_id: EntryId,
    pub prompt: String,
    pub sections: Vec<PromptSection>,
    pub tools: Vec<String>,
}

/// Latest prompt snapshot on the session's current path.
pub fn latest_prompt_snapshot(
    session: &Session,
) -> Result<Option<PromptSnapshotRecord>, LoomError> {
    let path = session.current_path()?;
    let mut latest = None;
    for entry in path {
        if let EntryKind::PromptSnapshot {
            prompt,
            sections,
            tools,
            ..
        } = &entry.kind
        {
            latest = Some(PromptSnapshotRecord {
                entry_id: entry.id.clone(),
                prompt: prompt.clone(),
                sections: sections.clone(),
                tools: tools.clone(),
            });
        }
    }
    Ok(latest)
}

/// Append a prompt snapshot entry when the prompt changed since the latest
/// snapshot on the current path; returns `Ok(None)` when nothing changed.
pub fn record_prompt_snapshot(
    store: &dyn SessionStore,
    session_id: &str,
    prompt: &str,
    sections: &[PromptSection],
    tools: &[String],
) -> Result<Option<SessionEntry>, LoomError> {
    store.append_transaction(session_id, &mut |session| {
        let previous = latest_prompt_snapshot(session)?;
        let (changed_sections, tools_changed) = match &previous {
            None => (None, false),
            Some(prev) => {
                if prev.prompt == prompt
                    && prev.sections.as_slice() == sections
                    && prev.tools.as_slice() == tools
                {
                    return Ok(None);
                }
                let next = SystemPrompt {
                    sections: sections.to_vec(),
                };
                let prev_prompt = SystemPrompt {
                    sections: prev.sections.clone(),
                };
                let mut changed = next.diff(&prev_prompt).changed_sections;
                if changed.is_empty() && prev.prompt != prompt {
                    // Rendered system text changed outside `SystemPrompt.sections`
                    // (for example via a `before_provider_request` hook).
                    changed.push("system".to_string());
                }
                (Some(changed), prev.tools.as_slice() != tools)
            }
        };
        Ok(Some(EntryKind::PromptSnapshot {
            prompt: prompt.to_string(),
            sections: sections.to_vec(),
            tools: tools.to_vec(),
            changed_sections,
            tools_changed,
        }))
    })
}
