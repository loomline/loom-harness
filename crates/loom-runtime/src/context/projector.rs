//! Runtime implementation of [`loom_core::RequestProjector`].
//!
//! Manages epoch transitions, intra-epoch frozen microcompact overrides,
//! per-attempt media capping (`limit_context_media`), canonical prefix
//! stability measurement, and [`ContextReport`] emission.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, media_token_estimate};
use loom_core::{
    ContentBlock, HookDispatchSummary, HookRegistry, LoomError, Message, MiddlewareReport,
    ProjectionInput, RequestProjector, Role, SystemPrompt, ToolDefinition, Toolkit,
};
use loom_session::{
    EntryId, EntryKind, MicroCompactionConfig, SessionStore, limit_context_media,
    microcompact_tool_batches,
};

use super::epoch::{
    EpochSwitchReason, sha256_hex, system_prompt_digest, tool_definitions_with_digests,
    tool_schema_digest,
};
use super::ledger::{CompactedView, ProjectionLedger};
use super::provenance::{ProvenanceFormatter, record_newly_formatted_s2_digests};
use super::report::{ContextReport, ContextReportObserver};
use super::s3_budget::S3GateStats;

/// Default idle cache TTL after which intra-epoch microcompaction becomes
/// eligible to reclaim older tool batches (5 minutes).
pub const DEFAULT_IDLE_CACHE_TTL: Duration = Duration::from_secs(300);

/// Deterministic monotonic clock callback injected into
/// [`RuntimeRequestProjector`] for idle cache TTL evaluation.
pub type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

fn default_clock() -> ClockFn {
    Arc::new(Instant::now)
}

struct SessionAnchors {
    leaf_id: Option<EntryId>,
    path_ids: Vec<EntryId>,
    latest_compaction_id: Option<EntryId>,
    call_entry_ids: HashMap<String, EntryId>,
}

/// Reader callback supplying aggregate [`HookDispatchSummary`] counters.
pub type HookSummaryReader = Arc<dyn Fn() -> Option<HookDispatchSummary> + Send + Sync>;

/// Reader callback supplying the latest metadata-only [`MiddlewareReport`].
pub type MiddlewareReportReader = Arc<dyn Fn() -> Option<MiddlewareReport> + Send + Sync>;

/// Reader callback supplying the active [`Toolkit::catalog_generation`].
pub type CatalogGenerationReader = Arc<dyn Fn() -> u64 + Send + Sync>;

/// Session-aware [`RequestProjector`] installed on `RuntimeSession`'s `Agent`
/// unless overridden or disabled by the host.
pub struct RuntimeRequestProjector {
    ledger: Arc<Mutex<ProjectionLedger>>,
    store: Option<Arc<dyn SessionStore>>,
    session_id: Arc<Mutex<String>>,
    max_context_images: Arc<AtomicUsize>,
    microcompact_config: MicroCompactionConfig,
    clock: ClockFn,
    idle_cache_ttl: Arc<Mutex<Option<Duration>>>,
    soft_limit_tokens: Arc<Mutex<Option<usize>>>,
    tool_compactability: Arc<Mutex<HashMap<String, bool>>>,
    tool_compactability_configured: AtomicBool,
    observers: Arc<Mutex<Vec<Arc<dyn ContextReportObserver>>>>,
    last_report: Arc<Mutex<Option<ContextReport>>>,
    defer_observer_notify: AtomicBool,
    pending_observer_report: Arc<Mutex<Option<ContextReport>>>,
    hook_summary_reader: Arc<Mutex<Option<HookSummaryReader>>>,
    middleware_report_reader: Arc<Mutex<Option<MiddlewareReportReader>>>,
    last_middleware_report: Arc<Mutex<Option<MiddlewareReport>>>,
    catalog_generation_reader: Arc<Mutex<Option<CatalogGenerationReader>>>,
    provenance_formatter: Arc<Mutex<Option<Arc<dyn ProvenanceFormatter>>>>,
    last_formatted_s2_digests: Arc<Mutex<HashSet<String>>>,
}

impl RuntimeRequestProjector {
    /// Build a projector attached to a session store and shared session id slot.
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
        max_context_images: usize,
    ) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(ProjectionLedger::new())),
            store: Some(store),
            session_id,
            max_context_images: Arc::new(AtomicUsize::new(max_context_images)),
            microcompact_config: MicroCompactionConfig::default(),
            clock: default_clock(),
            idle_cache_ttl: Arc::new(Mutex::new(Some(DEFAULT_IDLE_CACHE_TTL))),
            soft_limit_tokens: Arc::new(Mutex::new(None)),
            tool_compactability: Arc::new(Mutex::new(HashMap::new())),
            tool_compactability_configured: AtomicBool::new(false),
            observers: Arc::new(Mutex::new(Vec::new())),
            last_report: Arc::new(Mutex::new(None)),
            defer_observer_notify: AtomicBool::new(false),
            pending_observer_report: Arc::new(Mutex::new(None)),
            hook_summary_reader: Arc::new(Mutex::new(None)),
            middleware_report_reader: Arc::new(Mutex::new(None)),
            last_middleware_report: Arc::new(Mutex::new(None)),
            catalog_generation_reader: Arc::new(Mutex::new(None)),
            provenance_formatter: Arc::new(Mutex::new(None)),
            last_formatted_s2_digests: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Build a standalone projector without a backing `SessionStore` (useful
    /// for unit tests and in-memory secondary hosts).
    pub fn standalone(max_context_images: usize) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(ProjectionLedger::new())),
            store: None,
            session_id: Arc::new(Mutex::new(String::new())),
            max_context_images: Arc::new(AtomicUsize::new(max_context_images)),
            microcompact_config: MicroCompactionConfig::default(),
            clock: default_clock(),
            idle_cache_ttl: Arc::new(Mutex::new(Some(DEFAULT_IDLE_CACHE_TTL))),
            soft_limit_tokens: Arc::new(Mutex::new(None)),
            tool_compactability: Arc::new(Mutex::new(HashMap::new())),
            tool_compactability_configured: AtomicBool::new(false),
            observers: Arc::new(Mutex::new(Vec::new())),
            last_report: Arc::new(Mutex::new(None)),
            defer_observer_notify: AtomicBool::new(false),
            pending_observer_report: Arc::new(Mutex::new(None)),
            hook_summary_reader: Arc::new(Mutex::new(None)),
            middleware_report_reader: Arc::new(Mutex::new(None)),
            last_middleware_report: Arc::new(Mutex::new(None)),
            catalog_generation_reader: Arc::new(Mutex::new(None)),
            provenance_formatter: Arc::new(Mutex::new(None)),
            last_formatted_s2_digests: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    /// Configure the [`ProvenanceFormatter`] applied to explicitly untrusted S2
    /// messages during projection (before prefix-stability hashing).
    pub fn with_provenance_formatter(
        self,
        formatter: Option<Arc<dyn ProvenanceFormatter>>,
    ) -> Self {
        self.set_provenance_formatter(formatter);
        self
    }

    pub fn set_provenance_formatter(&self, formatter: Option<Arc<dyn ProvenanceFormatter>>) {
        *self
            .provenance_formatter
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = formatter;
    }

    pub(crate) fn with_shared_provenance_formatter(
        mut self,
        slot: Arc<Mutex<Option<Arc<dyn ProvenanceFormatter>>>>,
    ) -> Self {
        self.provenance_formatter = slot;
        self
    }

    pub(crate) fn take_formatted_s2_digests(&self) -> HashSet<String> {
        std::mem::take(
            &mut *self
                .last_formatted_s2_digests
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    pub fn with_microcompact_config(mut self, config: MicroCompactionConfig) -> Self {
        self.microcompact_config = config;
        self
    }

    /// Inject a deterministic monotonic clock for idle cache TTL evaluation.
    pub fn with_clock(mut self, clock: ClockFn) -> Self {
        self.clock = clock;
        self
    }

    /// Configure the idle cache TTL trigger (`None` disables the idle-TTL trigger).
    pub fn with_idle_cache_ttl(self, ttl: Option<Duration>) -> Self {
        self.set_idle_cache_ttl(ttl);
        self
    }

    /// Configure the soft token limit trigger for intra-epoch batch microcompaction.
    pub fn with_soft_limit_tokens(self, soft_limit_tokens: Option<usize>) -> Self {
        self.set_soft_limit_tokens(soft_limit_tokens);
        self
    }

    pub fn set_idle_cache_ttl(&self, ttl: Option<Duration>) {
        *self
            .idle_cache_ttl
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ttl;
    }

    pub fn set_soft_limit_tokens(&self, soft_limit_tokens: Option<usize>) {
        *self
            .soft_limit_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = soft_limit_tokens;
    }

    /// Explicitly set per-tool result compactability flags (`true` = eligible
    /// for microcompaction, `false` = protected).
    pub fn set_tool_compactability(&self, map: HashMap<String, bool>) {
        *self
            .tool_compactability
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = map;
        self.tool_compactability_configured
            .store(true, Ordering::SeqCst);
    }

    /// Populate per-tool result compactability from every tool's
    /// [`loom_core::ToolSpec::is_result_compactable`] metadata.
    pub fn sync_toolkit_compactability(&self, toolkit: &Toolkit) {
        let mut map = HashMap::new();
        for tool in toolkit.all_tools() {
            let spec = tool.spec();
            map.insert(spec.name.clone(), spec.is_result_compactable());
        }
        self.set_tool_compactability(map);
    }

    pub fn add_observer(&self, observer: Arc<dyn ContextReportObserver>) {
        self.observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(observer);
    }

    pub fn set_observer(&self, observer: Option<Arc<dyn ContextReportObserver>>) {
        let mut guard = self.observers.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        if let Some(observer) = observer {
            guard.push(observer);
        }
    }

    /// Atomically replace the full observer list under a single lock.
    pub fn set_observers(&self, observers: Vec<Arc<dyn ContextReportObserver>>) {
        *self.observers.lock().unwrap_or_else(|e| e.into_inner()) = observers;
    }

    pub fn set_max_context_images(&self, max_images: usize) {
        self.max_context_images.store(max_images, Ordering::SeqCst);
    }

    /// Bind a [`HookRegistry`] whose aggregate [`HookDispatchSummary`] is
    /// embedded in emitted [`ContextReport`] values via a weak reader so no
    /// reference cycle can form with hooks holding this projector.
    pub fn set_hook_registry(&self, hooks: Option<&HookRegistry>) {
        let reader = hooks.map(|reg| Arc::new(reg.weak_summary_reader()) as HookSummaryReader);
        self.set_hook_summary_reader(reader);
    }

    /// Bind a reader callback supplying aggregate [`HookDispatchSummary`] counters.
    pub fn set_hook_summary_reader(&self, reader: Option<HookSummaryReader>) {
        *self
            .hook_summary_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reader;
    }

    /// Bind a reader callback supplying the latest [`MiddlewareReport`].
    pub fn set_middleware_report_reader(&self, reader: Option<MiddlewareReportReader>) {
        *self
            .middleware_report_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reader;
    }

    /// Bind a reader callback supplying [`Toolkit::catalog_generation`] (C9).
    pub fn set_catalog_generation_reader(&self, reader: Option<CatalogGenerationReader>) {
        *self
            .catalog_generation_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reader;
    }

    /// Attach a [`Toolkit`] whose monotonic `catalog_generation()` drives C9
    /// epoch transitions when active tools change or are revoked.
    pub fn with_toolkit_generation(self, toolkit: &Toolkit) -> Self {
        let toolkit = toolkit.clone();
        self.set_catalog_generation_reader(Some(Arc::new(move || toolkit.catalog_generation())));
        self
    }

    fn current_catalog_generation(&self) -> Option<u64> {
        let reader = self
            .catalog_generation_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        reader.map(|read| read())
    }

    /// Explicitly record a [`MiddlewareReport`] onto this projector.
    pub fn record_middleware_report(&self, report: MiddlewareReport) {
        *self
            .last_middleware_report
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(report);
    }

    pub(crate) fn current_hook_summary(&self) -> Option<HookDispatchSummary> {
        let reader = self
            .hook_summary_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        reader.and_then(|read| read())
    }

    pub(crate) fn current_middleware_report(&self) -> Option<MiddlewareReport> {
        let reader = self
            .middleware_report_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(reader) = reader
            && let Some(report) = reader()
        {
            return Some(report);
        }
        self.last_middleware_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// When enabled, `project()` stashes the report until
    /// [`Self::record_s3_stats`] finalizes S3 token/trim/drop metrics so
    /// observers receive a single complete [`ContextReport`] per request.
    pub(crate) fn set_defer_observer_notify(&self, defer: bool) {
        self.defer_observer_notify.store(defer, Ordering::SeqCst);
    }

    /// Record S3 budget-gate statistics onto the current request's
    /// [`ContextReport`] and flush any deferred observer notification.
    pub fn record_s3_stats(&self, stats: S3GateStats) {
        let hook_summary = self.current_hook_summary();
        let middleware_report = self.current_middleware_report();
        {
            let mut last = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(report) = last.as_mut() {
                report.s3_estimated_tokens = stats.estimated_tokens;
                report.s3_trimmed_count = stats.trimmed_count;
                report.s3_dropped_count = stats.dropped_count;
                report.hook_summary = hook_summary.clone();
                report.middleware_report = middleware_report.clone();
            }
        }
        let pending = self
            .pending_observer_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(mut report) = pending {
            report.s3_estimated_tokens = stats.estimated_tokens;
            report.s3_trimmed_count = stats.trimmed_count;
            report.s3_dropped_count = stats.dropped_count;
            report.hook_summary = hook_summary;
            report.middleware_report = middleware_report;
            let observers = self
                .observers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for observer in observers {
                observer.on_report(&report);
            }
        }
    }

    pub fn last_report(&self) -> Option<ContextReport> {
        self.last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn context_epoch(&self) -> u64 {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch_id
    }

    pub fn reset_epoch(&self, reason: EpochSwitchReason) {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset(reason);
    }

    /// Synchronize the ledger's tracked leaf id with the current session store
    /// leaf after a turn finishes persisting entries.
    pub fn sync_session_leaf(&self) {
        let Some(store) = &self.store else {
            return;
        };
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Ok(session) = store.load(&session_id) {
            self.ledger
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .sync_leaf(session.leaf);
        }
    }

    fn inspect_session_anchors(&self) -> SessionAnchors {
        let empty = || SessionAnchors {
            leaf_id: None,
            path_ids: Vec::new(),
            latest_compaction_id: None,
            call_entry_ids: HashMap::new(),
        };
        let Some(store) = &self.store else {
            return empty();
        };
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Ok(session) = store.load(&session_id) else {
            return empty();
        };
        let Ok(path) = session.current_path() else {
            return SessionAnchors {
                leaf_id: session.leaf,
                path_ids: Vec::new(),
                latest_compaction_id: None,
                call_entry_ids: HashMap::new(),
            };
        };
        let path_ids: Vec<EntryId> = path.iter().map(|entry| entry.id.clone()).collect();
        let latest_compaction_id = path
            .iter()
            .rev()
            .find(|entry| matches!(entry.kind, EntryKind::Compaction { .. }))
            .map(|entry| entry.id.clone());
        let mut call_entry_ids = HashMap::new();
        for entry in path {
            if let EntryKind::Message { message } = &entry.kind {
                index_tool_result_entry_ids(&message.content, &entry.id, &mut call_entry_ids);
            }
        }
        SessionAnchors {
            leaf_id: session.leaf,
            path_ids,
            latest_compaction_id,
            call_entry_ids,
        }
    }
}

impl RequestProjector for RuntimeRequestProjector {
    fn project(&self, input: &ProjectionInput<'_>) -> Result<Vec<Message>, LoomError> {
        let now = (self.clock)();
        let anchors = self.inspect_session_anchors();
        let sys_digest = system_prompt_digest(input.system_prompt);
        let tool_defs = tool_definitions_with_digests(input.tools);
        let tools_digest = tool_schema_digest(input.tools);
        let max_images = self.max_context_images.load(Ordering::SeqCst);
        let s0_estimated_tokens = estimate_s0_tokens(input.system_prompt, input.tools);
        let compactability_configured = self.tool_compactability_configured.load(Ordering::SeqCst);
        let compactability_map = self
            .tool_compactability
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let is_compactable = |tool_name: &str| -> bool {
            if !compactability_configured {
                return true;
            }
            compactability_map.get(tool_name).copied().unwrap_or(false)
        };
        let current_catalog_gen = self.current_catalog_generation();
        let entry_id_for_call = |tool_call_id: &str| -> Option<String> {
            anchors.call_entry_ids.get(tool_call_id).cloned()
        };

        let (projected, report) = {
            let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
            let prev_prefix_bytes = ledger.last_stable_prefix_bytes.clone();
            let prev_omitted_media_count = ledger.last_omitted_media_count;

            let mut epoch_switch_reason: Option<EpochSwitchReason> = None;
            let mut tool_activation_extended = false;

            if !ledger.initialized {
                let reason = ledger
                    .pending_switch_reason
                    .take()
                    .unwrap_or(EpochSwitchReason::Initial);
                if ledger.epoch_id == 0 {
                    ledger.epoch_id = 1;
                }
                ledger.epoch_reason = reason;
                ledger.system_digest = sys_digest.clone();
                ledger.tool_schema_digest = tools_digest.clone();
                ledger.exposed_tool_defs = tool_defs;
                ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                ledger.last_leaf_id = anchors.leaf_id;
                ledger.catalog_generation = current_catalog_gen;
                ledger.frozen_overrides.clear();
                ledger.last_omitted_media_count = 0;
                ledger.initialized = true;
                epoch_switch_reason = Some(reason);
            } else {
                // Priority order for epoch transitions:
                // BranchSwitch > DurableCompaction > SystemPromptChanged > ToolSchemaChanged.
                let branch_switched =
                    ledger.invalidate_if_leaf_diverged(anchors.leaf_id.as_ref(), &anchors.path_ids);
                if branch_switched {
                    epoch_switch_reason = Some(EpochSwitchReason::BranchSwitch);
                }

                let compacted = input.compaction_attempt > 0
                    || anchors.latest_compaction_id != ledger.s1_compaction_entry_id;
                if compacted && epoch_switch_reason.is_none() {
                    ledger.bump_epoch(EpochSwitchReason::DurableCompaction);
                    epoch_switch_reason = Some(EpochSwitchReason::DurableCompaction);
                }

                if epoch_switch_reason.is_none() && sys_digest != ledger.system_digest {
                    ledger.bump_epoch(EpochSwitchReason::SystemPromptChanged);
                    epoch_switch_reason = Some(EpochSwitchReason::SystemPromptChanged);
                }

                if epoch_switch_reason.is_none()
                    && ledger.evaluate_catalog_generation(current_catalog_gen)
                {
                    epoch_switch_reason = Some(EpochSwitchReason::ToolSchemaChanged);
                }

                if epoch_switch_reason.is_some() {
                    // Already starting a new epoch: refresh all S0/S1/leaf
                    // baselines without double-bumping epoch_id.
                    ledger.system_digest = sys_digest.clone();
                    ledger.tool_schema_digest = tools_digest.clone();
                    ledger.exposed_tool_defs = tool_defs;
                    ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                    ledger.last_leaf_id = anchors.leaf_id;
                    ledger.catalog_generation = current_catalog_gen;
                } else {
                    let s0 =
                        ledger.evaluate_s0(sys_digest.clone(), tools_digest.clone(), tool_defs);
                    if s0.epoch_bumped {
                        epoch_switch_reason = s0.reason;
                    }
                    tool_activation_extended = s0.tool_activation_extended;
                    ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                    ledger.last_leaf_id = anchors.leaf_id;
                    ledger.catalog_generation = current_catalog_gen;
                }
            }

            // Apply epoch-consistent batch microcompaction:
            // - At epoch start, evaluate `microcompact_tool_batches` once and
            //   freeze any applied overrides in `ledger.frozen_overrides`.
            // - Within an active epoch, replay `ledger.frozen_overrides`
            //   unchanged unless token pressure (`soft_limit_tokens`) or idle
            //   cache TTL triggers `microcompact_tool_batches` with sufficient
            //   savings (`applied == true`), in which case bump to a new
            //   `Microcompact` epoch and freeze the updated overrides.
            let (mut projected, microcompacted_count) = if epoch_switch_reason.is_some() {
                let outcome = microcompact_tool_batches(
                    input.messages,
                    &self.microcompact_config,
                    is_compactable,
                    entry_id_for_call,
                );
                if outcome.applied {
                    let overrides =
                        capture_microcompact_overrides(input.messages, &outcome.messages);
                    let count = overrides.len();
                    ledger.frozen_overrides = overrides;
                    (outcome.messages, count)
                } else {
                    ledger.frozen_overrides.clear();
                    (input.messages.to_vec(), 0)
                }
            } else {
                let mut current = input.messages.to_vec();
                let mut count = apply_frozen_overrides(&mut current, &ledger.frozen_overrides);
                let current_request_tokens =
                    s0_estimated_tokens.saturating_add(estimate_messages_tokens(&current));
                let soft_limit = *self
                    .soft_limit_tokens
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let pressure_triggered =
                    soft_limit.is_some_and(|limit| limit > 0 && current_request_tokens >= limit);
                let idle_ttl = *self
                    .idle_cache_ttl
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let ttl_triggered = match (idle_ttl, ledger.last_request_at) {
                    (Some(ttl), Some(last)) => now.saturating_duration_since(last) >= ttl,
                    _ => false,
                };
                if pressure_triggered || ttl_triggered {
                    let outcome = microcompact_tool_batches(
                        &current,
                        &self.microcompact_config,
                        is_compactable,
                        entry_id_for_call,
                    );
                    if outcome.applied {
                        let overrides =
                            capture_microcompact_overrides(input.messages, &outcome.messages);
                        count = overrides.len();
                        ledger.epoch_id = ledger.epoch_id.saturating_add(1);
                        ledger.epoch_reason = EpochSwitchReason::Microcompact;
                        ledger.frozen_overrides = overrides;
                        epoch_switch_reason = Some(EpochSwitchReason::Microcompact);
                        current = outcome.messages;
                    }
                }
                (current, count)
            };

            // Media capping always runs on every attempt, including
            // post-compaction re-projections.
            let omitted_media_count = limit_context_media(&mut projected, max_images);

            // Apply the session ProvenanceFormatter to explicitly untrusted S2
            // messages before hashing `S0 + S1 + S2` so prefix stability and S2
            // token estimates reflect the actual formatted bytes.
            let mut formatted_s2_digests = HashSet::new();
            if let Some(formatter) = self
                .provenance_formatter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                for message in &mut projected {
                    let before = message.clone();
                    formatter.format_s2_message(message);
                    if *message != before {
                        record_newly_formatted_s2_digests(
                            &before,
                            message,
                            &mut formatted_s2_digests,
                        );
                    }
                }
            }
            *self
                .last_formatted_s2_digests
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = formatted_s2_digests;

            let current_prefix_bytes =
                encode_stable_prefix(input.system_prompt, input.tools, &projected);
            let stable_prefix_hash = sha256_hex(&current_prefix_bytes);
            let lcp_bytes = longest_common_prefix_len(&prev_prefix_bytes, &current_prefix_bytes);

            let first_unexpected_divergence = if epoch_switch_reason.is_some() {
                None
            } else if !tool_activation_extended && lcp_bytes < prev_prefix_bytes.len() {
                if omitted_media_count > prev_omitted_media_count {
                    // Request-only media cap replaced an image in previously
                    // sent history: promote to an explicit Microcompact epoch
                    // while preserving `frozen_overrides` already applied to
                    // `projected` so the next turn does not revert compacted
                    // tool results back to raw text.
                    ledger.epoch_id = ledger.epoch_id.saturating_add(1);
                    ledger.epoch_reason = EpochSwitchReason::Microcompact;
                    epoch_switch_reason = Some(EpochSwitchReason::Microcompact);
                    None
                } else {
                    Some(lcp_bytes)
                }
            } else {
                None
            };

            ledger.last_stable_prefix_bytes = current_prefix_bytes;
            ledger.last_omitted_media_count = omitted_media_count;
            ledger.last_request_at = Some(now);

            let (s1_estimated_tokens, s2_estimated_tokens) = estimate_s1_s2_tokens(&projected);

            let report = ContextReport {
                context_epoch: ledger.epoch_id,
                epoch_switch_reason,
                s0_estimated_tokens,
                s1_estimated_tokens,
                s2_estimated_tokens,
                s3_estimated_tokens: 0,
                s3_trimmed_count: 0,
                s3_dropped_count: 0,
                system_digest: sys_digest,
                tool_schema_digest: tools_digest,
                stable_prefix_hash,
                lcp_bytes,
                first_unexpected_divergence,
                tool_activation_extended,
                microcompacted_count,
                omitted_media_count,
                hook_summary: self.current_hook_summary(),
                middleware_report: self.current_middleware_report(),
            };
            (projected, report)
        };

        *self.last_report.lock().unwrap_or_else(|e| e.into_inner()) = Some(report.clone());
        if self.defer_observer_notify.load(Ordering::SeqCst) {
            *self
                .pending_observer_report
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(report);
        } else {
            let observers = self
                .observers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for observer in observers {
                observer.on_report(&report);
            }
        }

        Ok(projected)
    }
}

fn index_tool_result_entry_ids(
    blocks: &[ContentBlock],
    entry_id: &EntryId,
    out: &mut HashMap<String, EntryId>,
) {
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } = block
        {
            if !tool_call_id.is_empty() {
                out.insert(tool_call_id.clone(), entry_id.clone());
            }
            index_tool_result_entry_ids(content, entry_id, out);
        }
    }
}

fn tool_result_key(tool_call_id: &str, msg_idx: usize, path: &str) -> String {
    if !tool_call_id.is_empty() {
        tool_call_id.to_string()
    } else {
        format!("msg:{msg_idx}:{path}")
    }
}

fn capture_block_overrides(
    msg_idx: usize,
    prefix: &str,
    canonical: &[ContentBlock],
    compacted: &[ContentBlock],
    out: &mut HashMap<String, CompactedView>,
) {
    for (blk_idx, (orig, comp)) in canonical.iter().zip(compacted.iter()).enumerate() {
        if let (
            ContentBlock::ToolResult {
                tool_call_id,
                content: orig_content,
                ..
            },
            ContentBlock::ToolResult {
                content: comp_content,
                ..
            },
        ) = (orig, comp)
        {
            let path = if prefix.is_empty() {
                blk_idx.to_string()
            } else {
                format!("{prefix}.{blk_idx}")
            };
            if orig_content != comp_content {
                let key = tool_result_key(tool_call_id, msg_idx, &path);
                out.insert(
                    key,
                    CompactedView {
                        content: comp_content.clone(),
                    },
                );
            } else {
                capture_block_overrides(msg_idx, &path, orig_content, comp_content, out);
            }
        }
    }
}

fn capture_microcompact_overrides(
    canonical: &[Message],
    compacted: &[Message],
) -> HashMap<String, CompactedView> {
    let mut overrides = HashMap::new();
    for (msg_idx, (orig, comp)) in canonical.iter().zip(compacted.iter()).enumerate() {
        capture_block_overrides(msg_idx, "", &orig.content, &comp.content, &mut overrides);
    }
    overrides
}

fn apply_block_overrides(
    msg_idx: usize,
    prefix: &str,
    blocks: &mut [ContentBlock],
    overrides: &HashMap<String, CompactedView>,
) -> usize {
    let mut applied = 0usize;
    for (blk_idx, block) in blocks.iter_mut().enumerate() {
        if let ContentBlock::ToolResult {
            tool_call_id,
            content,
            ..
        } = block
        {
            let path = if prefix.is_empty() {
                blk_idx.to_string()
            } else {
                format!("{prefix}.{blk_idx}")
            };
            let key = tool_result_key(tool_call_id, msg_idx, &path);
            if let Some(view) = overrides.get(&key) {
                *content = view.content.clone();
                applied += 1;
            } else {
                applied += apply_block_overrides(msg_idx, &path, content, overrides);
            }
        }
    }
    applied
}

fn apply_frozen_overrides(
    messages: &mut [Message],
    overrides: &HashMap<String, CompactedView>,
) -> usize {
    if overrides.is_empty() {
        return 0;
    }
    let mut applied = 0usize;
    for (msg_idx, message) in messages.iter_mut().enumerate() {
        applied += apply_block_overrides(msg_idx, "", &mut message.content, overrides);
    }
    applied
}

/// Encode `S0 + S1 + S2` as an append-only canonical byte stream (one JSON
/// record per line) so appending messages to `S2` preserves every preceding
/// byte without closing-bracket divergence.
fn encode_stable_prefix(
    system_prompt: &SystemPrompt,
    tools: &[ToolDefinition],
    messages: &[Message],
) -> Vec<u8> {
    let rendered_system = system_prompt.render();
    let mut bytes = Vec::with_capacity(rendered_system.len() + 256);
    bytes.extend_from_slice(b"S0:");
    if let Ok(encoded) = serde_json::to_vec(&rendered_system) {
        bytes.extend_from_slice(&encoded);
    }
    bytes.push(b'\n');
    for tool in tools {
        bytes.extend_from_slice(b"T:");
        if let Ok(encoded) = serde_json::to_vec(tool) {
            bytes.extend_from_slice(&encoded);
        }
        bytes.push(b'\n');
    }
    for message in messages {
        bytes.extend_from_slice(b"M:");
        if let Ok(encoded) = serde_json::to_vec(message) {
            bytes.extend_from_slice(&encoded);
        }
        bytes.push(b'\n');
    }
    bytes
}

fn longest_common_prefix_len(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn estimate_s0_tokens(system_prompt: &SystemPrompt, tools: &[ToolDefinition]) -> usize {
    let mut chars = system_prompt.render().chars().count();
    for tool in tools {
        chars = chars.saturating_add(
            tool.name.chars().count()
                + tool.description.chars().count()
                + tool.parameters.to_string().chars().count(),
        );
    }
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

fn estimate_blocks_chars(blocks: &[ContentBlock]) -> usize {
    blocks.iter().fold(0usize, |acc, block| {
        let block_chars = match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => name.chars().count() + arguments.to_string().chars().count(),
            ContentBlock::ToolResult { content, .. } => estimate_blocks_chars(content),
            ContentBlock::Media { kind, .. } => {
                media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            }
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                kind.chars().count() + data.to_string().chars().count()
            }
        };
        acc.saturating_add(block_chars)
    })
}

fn estimate_messages_tokens(messages: &[Message]) -> usize {
    let chars = messages.iter().fold(0usize, |acc, msg| {
        acc.saturating_add(estimate_blocks_chars(&msg.content))
    });
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

fn is_compaction_summary(message: &Message) -> bool {
    message.role == Role::User
        && message.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Text { text } if text.starts_with("[compaction summary]\n")
            )
        })
}

fn estimate_s1_s2_tokens(messages: &[Message]) -> (usize, usize) {
    if messages.first().is_some_and(is_compaction_summary) {
        (
            estimate_messages_tokens(&messages[..1]),
            estimate_messages_tokens(&messages[1..]),
        )
    } else {
        (0, estimate_messages_tokens(messages))
    }
}

#[cfg(test)]
mod tests {
    use loom_core::{
        ContentBlock, MediaKind, MediaSource, Message, ModelParams, ProjectionInput,
        RequestProjector, Role, SystemPrompt,
    };
    use loom_session::MicroCompactionConfig;

    use super::*;

    fn image_user_message(label: &str) -> Message {
        Message::new(
            Role::User,
            vec![
                ContentBlock::text(label),
                ContentBlock::Media {
                    kind: MediaKind::Image,
                    media_type: "image/png".to_string(),
                    source: MediaSource::Base64 {
                        data: "aGVsbG8=".to_string(),
                    },
                    name: Some(format!("{label}.png")),
                },
            ],
        )
    }

    #[test]
    fn media_cap_epoch_promotion_preserves_frozen_microcompact_overrides() {
        let projector = RuntimeRequestProjector::standalone(1).with_microcompact_config(
            MicroCompactionConfig {
                keep_batches: 0,
                max_tool_result_chars: 32,
                min_savings_tokens: 1,
                ..MicroCompactionConfig::default()
            },
        );
        let prompt = SystemPrompt::default();
        let params = ModelParams::default();

        // Turn 1 (epoch 1): 2 user turns so the older tool result is frozen
        // in `frozen_overrides`, plus 1 image (within max_images = 1).
        let big_output = "x".repeat(200);
        let mut messages = vec![
            image_user_message("turn-1"),
            Message::assistant(vec![ContentBlock::tool_call(
                "call-1",
                "read",
                serde_json::json!({}),
            )]),
            Message::tool_results(vec![ContentBlock::tool_result(
                "call-1",
                Some("read".to_string()),
                vec![ContentBlock::text(big_output)],
                false,
            )]),
            Message::user("turn-2"),
        ];

        let first = projector
            .project(&ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                params: &params,
                compaction_attempt: 0,
            })
            .expect("first projection");
        let first_report = projector.last_report().expect("first report");
        assert_eq!(first_report.context_epoch, 1);
        assert_eq!(first_report.microcompacted_count, 1);
        assert_eq!(first_report.omitted_media_count, 0);

        // Turn 2: append a second image so `limit_context_media` omits the
        // older image in previously sent history and promotes to epoch 2.
        messages.push(Message::assistant(vec![ContentBlock::text("ack")]));
        messages.push(image_user_message("turn-3"));
        let second = projector
            .project(&ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                params: &params,
                compaction_attempt: 0,
            })
            .expect("second projection");
        let second_report = projector.last_report().expect("second report");
        assert_eq!(second_report.context_epoch, 2);
        assert_eq!(
            second_report.epoch_switch_reason,
            Some(EpochSwitchReason::Microcompact)
        );
        assert_eq!(second_report.omitted_media_count, 1);
        assert_eq!(second_report.microcompacted_count, 1);
        assert_eq!(second[2], first[2]);

        // Turn 3: append plain text. Frozen override from call-1 MUST remain
        // active (no revert to raw 200-char output, zero unexpected divergence).
        messages.push(Message::assistant(vec![ContentBlock::text("ack-2")]));
        messages.push(Message::user("turn-4"));
        let third = projector
            .project(&ProjectionInput {
                messages: &messages,
                system_prompt: &prompt,
                tools: &[],
                params: &params,
                compaction_attempt: 0,
            })
            .expect("third projection");
        let third_report = projector.last_report().expect("third report");
        assert_eq!(third_report.context_epoch, 2);
        assert_eq!(third_report.epoch_switch_reason, None);
        assert_eq!(third_report.first_unexpected_divergence, None);
        assert_eq!(third_report.microcompacted_count, 1);
        assert_eq!(third[2], first[2]);
    }
}
