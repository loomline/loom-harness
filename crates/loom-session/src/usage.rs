use std::collections::BTreeMap;

use loom_core::{LoomError, Usage};

use crate::entry::{EntryKind, SessionEntry};
use crate::session::Session;
use crate::store::SessionStore;

/// Token totals for one model (or unattributed usage) across the session's
/// current path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageTotals {
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub reasoning_tokens: Option<u64>,
}

/// Aggregate every `Usage` entry on the session's current path grouped by
/// model. Unlike [`latest_usage`], compaction does not reset these totals: they
/// report lifetime spend for the current branch. Rows are ordered by model id
/// ascending, with unattributed (`None`) usage first.
pub fn usage_totals(session: &Session) -> Result<Vec<ModelUsageTotals>, LoomError> {
    let path = session.current_path()?;
    let mut by_model: BTreeMap<Option<String>, ModelUsageTotals> = BTreeMap::new();
    for entry in path {
        let EntryKind::Usage { usage, model } = &entry.kind else {
            continue;
        };
        let totals = by_model
            .entry(model.clone())
            .or_insert_with(|| ModelUsageTotals {
                model: model.clone(),
                input_tokens: 0,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                reasoning_tokens: None,
            });
        totals.input_tokens = totals.input_tokens.saturating_add(usage.input_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(usage.output_tokens);
        totals.cache_read_input_tokens = totals
            .cache_read_input_tokens
            .saturating_add(usage.cache_read_input_tokens.unwrap_or(0));
        totals.cache_creation_input_tokens = totals
            .cache_creation_input_tokens
            .saturating_add(usage.cache_creation_input_tokens.unwrap_or(0));
        if let Some(reasoning) = usage.reasoning_tokens {
            totals.reasoning_tokens = Some(
                totals
                    .reasoning_tokens
                    .unwrap_or(0)
                    .saturating_add(reasoning),
            );
        }
    }
    Ok(by_model.into_values().collect())
}

/// Latest `Usage` entry on the session's current path that still describes the
/// current context window, if any.
///
/// A `Compaction` entry resets the accounting: usage recorded before the latest
/// compaction reflects a larger, pre-compaction transcript and would otherwise
/// trigger repeated compaction before the model sees the compacted context.
pub fn latest_usage(session: &Session) -> Result<Option<Usage>, LoomError> {
    let path = session.current_path()?;
    let mut latest = None;
    for entry in path {
        match &entry.kind {
            EntryKind::Compaction { .. } => latest = None,
            EntryKind::Usage { usage, .. } => latest = Some(*usage),
            _ => {}
        }
    }
    Ok(latest)
}

/// Latest response model recorded in a `Usage` entry after the most recent
/// `ModelChange` on the current path, if any.
///
/// Resetting at `ModelChange` ensures switching to a different model stops
/// reporting the previous model's response identifier until the new model
/// produces a response.
pub fn latest_usage_model(session: &Session) -> Result<Option<String>, LoomError> {
    let path = session.current_path()?;
    let mut latest = None;
    for entry in path {
        match &entry.kind {
            EntryKind::ModelChange { .. } => latest = None,
            EntryKind::Usage { model, .. } => {
                if let Some(model) = model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
                    latest = Some(model.to_string());
                }
            }
            _ => {}
        }
    }
    Ok(latest)
}

/// Append a usage observation at the session's current leaf.
pub fn record_usage(
    store: &dyn SessionStore,
    session_id: &str,
    usage: &Usage,
    model: Option<&str>,
) -> Result<SessionEntry, LoomError> {
    store.append(
        session_id,
        EntryKind::Usage {
            usage: *usage,
            model: model.map(str::to_string),
        },
    )
}
