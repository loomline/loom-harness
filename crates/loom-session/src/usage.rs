use std::collections::BTreeMap;

use loom_core::{LoomError, Usage};

use crate::entry::{EntryKind, SessionEntry, UsageOrigin};
use crate::session::Session;
use crate::store::SessionStore;

/// Provider breakpoint alignment jitter at or below this threshold is ignored
/// when computing `missed_cache_tokens`.
pub const CACHE_MISS_NOISE_FLOOR_TOKENS: u64 = 1_024;

/// Single-call missed cached token threshold at or above which a structured
/// cache-miss diagnostic event should be emitted.
pub const CACHE_MISS_DIAGNOSTIC_THRESHOLD_TOKENS: u64 = 20_000;

/// Derived prompt-cache telemetry across `UsageOrigin::Main` calls on the
/// active branch path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheUsageTelemetry {
    pub session_cache_read_tokens: u64,
    pub session_prompt_tokens: u64,
    pub session_missed_cache_tokens: u64,
    pub prev_prompt_tokens: Option<u64>,
    pub missed_cache_tokens: Option<u64>,
    pub reported_cache: bool,
}

/// Incremental tracker computing noise-floored missed cached tokens across
/// consecutive `UsageOrigin::Main` responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheMissTracker {
    pub reported_cache: bool,
    pub prev_prompt_tokens: u64,
    pub session_cache_read_tokens: u64,
    pub session_prompt_tokens: u64,
    pub session_missed_cache_tokens: u64,
    pub last_prev_prompt_tokens: Option<u64>,
    pub last_missed_cache_tokens: Option<u64>,
}

impl CacheMissTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear the previous-prompt baseline at durable compaction or branch
    /// summary boundaries while preserving cumulative totals and the sticky
    /// `reported_cache` flag. Model switches must NOT call this so model-change
    /// cache misses remain visible.
    pub fn reset_boundary(&mut self) {
        self.prev_prompt_tokens = 0;
        self.last_prev_prompt_tokens = None;
        self.last_missed_cache_tokens = None;
    }

    /// Record one `UsageOrigin::Main` response and return its noise-floored
    /// missed cached token count.
    pub fn record_main(&mut self, usage: &Usage) -> u64 {
        let curr_prompt = usage.prompt_tokens();
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);
        let cache_write = usage.cache_creation_input_tokens.unwrap_or(0);
        if cache_read > 0 || cache_write > 0 {
            self.reported_cache = true;
        }
        let prev = self.prev_prompt_tokens;
        let missed = if self.reported_cache && prev > 0 {
            let raw = prev.min(curr_prompt).saturating_sub(cache_read);
            if raw > CACHE_MISS_NOISE_FLOOR_TOKENS {
                raw
            } else {
                0
            }
        } else {
            0
        };
        self.session_cache_read_tokens = self.session_cache_read_tokens.saturating_add(cache_read);
        self.session_prompt_tokens = self.session_prompt_tokens.saturating_add(curr_prompt);
        self.session_missed_cache_tokens = self.session_missed_cache_tokens.saturating_add(missed);
        self.last_prev_prompt_tokens = (prev > 0).then_some(prev);
        self.last_missed_cache_tokens = (self.reported_cache && prev > 0).then_some(missed);
        self.prev_prompt_tokens = curr_prompt;
        missed
    }

    pub fn snapshot(&self) -> CacheUsageTelemetry {
        CacheUsageTelemetry {
            session_cache_read_tokens: self.session_cache_read_tokens,
            session_prompt_tokens: self.session_prompt_tokens,
            session_missed_cache_tokens: self.session_missed_cache_tokens,
            prev_prompt_tokens: self.last_prev_prompt_tokens,
            missed_cache_tokens: self.last_missed_cache_tokens,
            reported_cache: self.reported_cache,
        }
    }
}

/// Token totals for one model (or unattributed usage) across the session's
/// current path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsageTotals {
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_creation_5m_input_tokens: Option<u64>,
    pub cache_creation_1h_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
}

/// Aggregate every `Usage` entry on the session's current path grouped by
/// model (including both `Main` and `Auxiliary` origins). Unlike
/// [`latest_usage`], compaction does not reset these totals: they report
/// lifetime spend for the current branch. Rows are ordered by model id
/// ascending, with unattributed (`None`) usage first.
pub fn usage_totals(session: &Session) -> Result<Vec<ModelUsageTotals>, LoomError> {
    let path = session.current_path()?;
    let mut by_model: BTreeMap<Option<String>, ModelUsageTotals> = BTreeMap::new();
    for entry in path {
        let EntryKind::Usage { usage, model, .. } = &entry.kind else {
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
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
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
        if let Some(write_5m) = usage.cache_creation_5m_input_tokens {
            totals.cache_creation_5m_input_tokens = Some(
                totals
                    .cache_creation_5m_input_tokens
                    .unwrap_or(0)
                    .saturating_add(write_5m),
            );
        }
        if let Some(write_1h) = usage.cache_creation_1h_input_tokens {
            totals.cache_creation_1h_input_tokens = Some(
                totals
                    .cache_creation_1h_input_tokens
                    .unwrap_or(0)
                    .saturating_add(write_1h),
            );
        }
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

/// Replay `UsageOrigin::Main` entries along the session's current path into a
/// [`CacheMissTracker`], preserving the exact live baseline (`prev_prompt_tokens`)
/// needed for the next call after resuming or switching sessions.
///
/// `Compaction` and `BranchSummary` entries reset the previous-prompt baseline;
/// `ModelChange` does not, so model-switch cache misses stay visible.
pub fn cache_miss_tracker(session: &Session) -> Result<CacheMissTracker, LoomError> {
    let path = session.current_path()?;
    let mut tracker = CacheMissTracker::new();
    for entry in path {
        match &entry.kind {
            EntryKind::Compaction { .. } | EntryKind::BranchSummary { .. } => {
                tracker.reset_boundary();
            }
            EntryKind::Usage { usage, origin, .. } if origin.is_main() => {
                tracker.record_main(usage);
            }
            _ => {}
        }
    }
    Ok(tracker)
}

/// Replay `UsageOrigin::Main` entries along the session's current path into a
/// [`CacheMissTracker`] and return the resulting [`CacheUsageTelemetry`].
///
/// `Compaction` and `BranchSummary` entries reset the previous-prompt baseline;
/// `ModelChange` does not, so model-switch cache misses stay visible.
pub fn cache_usage_telemetry(session: &Session) -> Result<CacheUsageTelemetry, LoomError> {
    Ok(cache_miss_tracker(session)?.snapshot())
}

/// Latest `UsageOrigin::Main` `Usage` entry on the session's current path that
/// still describes the current context window, if any.
///
/// Auxiliary job usage is excluded so background model jobs never clobber the
/// active context-window reading. A `Compaction` entry resets the accounting:
/// usage recorded before the latest compaction reflects a larger,
/// pre-compaction transcript and would otherwise trigger repeated compaction
/// before the model sees the compacted context.
pub fn latest_usage(session: &Session) -> Result<Option<Usage>, LoomError> {
    let path = session.current_path()?;
    let mut latest = None;
    for entry in path {
        match &entry.kind {
            EntryKind::Compaction { .. } => latest = None,
            EntryKind::Usage { usage, origin, .. } if origin.is_main() => latest = Some(*usage),
            _ => {}
        }
    }
    Ok(latest)
}

/// Latest response model recorded in a `UsageOrigin::Main` `Usage` entry after
/// the most recent `ModelChange` on the current path, if any.
///
/// Resetting at `ModelChange` ensures switching to a different model stops
/// reporting the previous model's response identifier until the new model
/// produces a response. Auxiliary job usage is ignored so background jobs do
/// not overwrite the main model identifier.
pub fn latest_usage_model(session: &Session) -> Result<Option<String>, LoomError> {
    let path = session.current_path()?;
    let mut latest = None;
    for entry in path {
        match &entry.kind {
            EntryKind::ModelChange { .. } => latest = None,
            EntryKind::Usage { model, origin, .. } if origin.is_main() => {
                if let Some(model) = model.as_deref().map(str::trim).filter(|m| !m.is_empty()) {
                    latest = Some(model.to_string());
                }
            }
            _ => {}
        }
    }
    Ok(latest)
}

/// Append a `UsageOrigin::Main` usage observation at the session's current leaf.
pub fn record_usage(
    store: &dyn SessionStore,
    session_id: &str,
    usage: &Usage,
    model: Option<&str>,
) -> Result<SessionEntry, LoomError> {
    record_usage_with_origin(store, session_id, usage, model, UsageOrigin::Main)
}

/// Append a usage observation with explicit [`UsageOrigin`] attribution at the
/// session's current leaf.
pub fn record_usage_with_origin(
    store: &dyn SessionStore,
    session_id: &str,
    usage: &Usage,
    model: Option<&str>,
    origin: UsageOrigin,
) -> Result<SessionEntry, LoomError> {
    store.append(
        session_id,
        EntryKind::Usage {
            usage: *usage,
            model: model.map(str::to_string),
            origin,
        },
    )
}
