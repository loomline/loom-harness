//! Runtime implementation of [`loom_core::RequestProjector`].
//!
//! Manages epoch transitions, intra-epoch frozen microcompact overrides,
//! per-attempt media capping (`limit_context_media`), canonical prefix
//! stability measurement, and [`ContextReport`] emission.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use loom_compaction::estimate_messages_tokens;
use loom_core::{
    HookDispatchSummary, HookRegistry, LoomError, Message, Middleware, MiddlewareReport,
    ModelRequest, ProjectionInput, RequestProjector, Toolkit,
};
use loom_session::{
    DEFAULT_MEDIA_HYSTERESIS_SLACK, MicroCompactionConfig, SessionStore,
    limit_context_media_with_hysteresis, microcompact_tool_batches_with_positions,
};

use super::epoch::{
    EpochSwitchReason, system_prompt_digest, tool_definitions_with_digests, tool_schema_digest,
};
use super::ledger::ProjectionLedger;
use super::pressure::{AnchorState, EpochUsageAnchor, effective_pressure, estimate_s0_tokens};
use super::projector_commit::{
    CommittedCallContext, ContextTelemetry, LoopCountersReader, LoopNudgeAcceptedHook,
    PendingCallContext, ProjectionCommitMiddleware, StagedProjection, commit_staged_into_ledger,
};
use super::projector_overrides::{
    SessionAnchors, align_message_entry_ids, apply_frozen_overrides,
    capture_microcompact_overrides, inspect_session_anchors,
};
use super::projector_policy::{
    MicrocompactEvalInput, allow_microcompact_outcome, estimate_invalidated_cached_tokens,
    evaluate_microcompact_precheck,
};
use super::provenance::{ProvenanceFormatter, record_newly_formatted_s2_digests};
use super::report::{
    ContextReport, ContextReportObserver, count_compacted_batches, push_bounded_context_events,
    report_to_protocol_events,
};
use super::s3_budget::S3GateStats;

/// Deterministic monotonic clock callback injected into
/// [`RuntimeRequestProjector`] for idle cache TTL evaluation.
pub type ClockFn = Arc<dyn Fn() -> Instant + Send + Sync>;

fn default_clock() -> ClockFn {
    Arc::new(Instant::now)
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
    pub(crate) ledger: Arc<Mutex<ProjectionLedger>>,
    store: Option<Arc<dyn SessionStore>>,
    session_id: Arc<Mutex<String>>,
    max_context_images: Arc<AtomicUsize>,
    media_hysteresis_slack: Arc<AtomicUsize>,
    microcompact_config: MicroCompactionConfig,
    clock: ClockFn,
    idle_cache_ttl: Arc<Mutex<Option<Duration>>>,
    soft_limit_tokens: Arc<Mutex<Option<usize>>>,
    input_limit_tokens: Arc<Mutex<Option<usize>>>,
    hard_input_limit_enabled: AtomicBool,
    compaction_middleware_disabled: AtomicBool,
    tool_compactability: Arc<Mutex<HashMap<String, bool>>>,
    tool_compactability_configured: AtomicBool,
    observers: Arc<Mutex<Vec<Arc<dyn ContextReportObserver>>>>,
    last_report: Arc<Mutex<Option<ContextReport>>>,
    staged_commit: AtomicBool,
    staged_projection: Arc<Mutex<Option<StagedProjection>>>,
    pending_call: Arc<Mutex<Option<PendingCallContext>>>,
    hook_summary_reader: Arc<Mutex<Option<HookSummaryReader>>>,
    middleware_report_reader: Arc<Mutex<Option<MiddlewareReportReader>>>,
    last_middleware_report: Arc<Mutex<Option<MiddlewareReport>>>,
    catalog_generation_reader: Arc<Mutex<Option<CatalogGenerationReader>>>,
    revocation_generation_reader: Arc<Mutex<Option<CatalogGenerationReader>>>,
    provenance_formatter: Arc<Mutex<Option<Arc<dyn ProvenanceFormatter>>>>,
    last_formatted_s2_digests: Arc<Mutex<HashSet<String>>>,
    pub(crate) telemetry: Arc<Mutex<ContextTelemetry>>,
    pub(crate) loop_counters_reader: Arc<Mutex<Option<LoopCountersReader>>>,
    pub(crate) loop_nudge_accepted: Arc<Mutex<Option<LoopNudgeAcceptedHook>>>,
    pub(crate) cache_tracker: Arc<Mutex<loom_session::CacheMissTracker>>,
    pub(crate) context_events: Arc<Mutex<VecDeque<loom_protocol::SessionEvent>>>,
}

impl RuntimeRequestProjector {
    /// Build a projector attached to a session store and shared session id slot.
    pub fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
        max_context_images: usize,
    ) -> Self {
        Self::construct(Some(store), session_id, max_context_images)
    }

    /// Build a standalone projector without a backing `SessionStore` (useful
    /// for unit tests and in-memory secondary hosts).
    pub fn standalone(max_context_images: usize) -> Self {
        Self::construct(
            None,
            Arc::new(Mutex::new(String::new())),
            max_context_images,
        )
    }

    fn construct(
        store: Option<Arc<dyn SessionStore>>,
        session_id: Arc<Mutex<String>>,
        max_context_images: usize,
    ) -> Self {
        Self {
            ledger: Arc::new(Mutex::new(ProjectionLedger::new())),
            store,
            session_id,
            max_context_images: Arc::new(AtomicUsize::new(max_context_images)),
            media_hysteresis_slack: Arc::new(AtomicUsize::new(DEFAULT_MEDIA_HYSTERESIS_SLACK)),
            microcompact_config: MicroCompactionConfig::default(),
            clock: default_clock(),
            idle_cache_ttl: Arc::new(Mutex::new(None)),
            soft_limit_tokens: Arc::new(Mutex::new(None)),
            input_limit_tokens: Arc::new(Mutex::new(None)),
            hard_input_limit_enabled: AtomicBool::new(false),
            compaction_middleware_disabled: AtomicBool::new(false),
            tool_compactability: Arc::new(Mutex::new(HashMap::new())),
            tool_compactability_configured: AtomicBool::new(false),
            observers: Arc::new(Mutex::new(Vec::new())),
            last_report: Arc::new(Mutex::new(None)),
            staged_commit: AtomicBool::new(false),
            staged_projection: Arc::new(Mutex::new(None)),
            pending_call: Arc::new(Mutex::new(None)),
            hook_summary_reader: Arc::new(Mutex::new(None)),
            middleware_report_reader: Arc::new(Mutex::new(None)),
            last_middleware_report: Arc::new(Mutex::new(None)),
            catalog_generation_reader: Arc::new(Mutex::new(None)),
            revocation_generation_reader: Arc::new(Mutex::new(None)),
            provenance_formatter: Arc::new(Mutex::new(None)),
            last_formatted_s2_digests: Arc::new(Mutex::new(HashSet::new())),
            telemetry: Arc::new(Mutex::new(ContextTelemetry::default())),
            loop_counters_reader: Arc::new(Mutex::new(None)),
            loop_nudge_accepted: Arc::new(Mutex::new(None)),
            cache_tracker: Arc::new(Mutex::new(loom_session::CacheMissTracker::new())),
            context_events: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    /// Build an innermost [`ProjectionCommitMiddleware`] paired with this
    /// projector for hosts composing `Agent` directly without `RuntimeSession`.
    pub fn commit_middleware(self: &Arc<Self>) -> Arc<dyn Middleware> {
        self.set_staged_commit(true);
        Arc::new(ProjectionCommitMiddleware::new(Arc::clone(self)))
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

    /// Configure the hard input token limit enforced at Step-5 fail-closed
    /// when `hard_input_limit_enabled` is active.
    pub fn with_input_limit_tokens(self, input_limit_tokens: Option<usize>) -> Self {
        self.set_input_limit_tokens(input_limit_tokens);
        self
    }

    /// Toggle Step-5 fail-closed hard `input_limit` enforcement at the
    /// pre-provider send boundary.
    pub fn with_hard_input_limit(self, enabled: bool) -> Self {
        self.set_hard_input_limit(enabled);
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

    pub fn set_input_limit_tokens(&self, input_limit_tokens: Option<usize>) {
        *self
            .input_limit_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = input_limit_tokens;
    }

    pub fn set_hard_input_limit(&self, enabled: bool) {
        self.hard_input_limit_enabled
            .store(enabled, Ordering::SeqCst);
    }

    pub fn set_compaction_middleware_disabled(&self, disabled: bool) {
        self.compaction_middleware_disabled
            .store(disabled, Ordering::SeqCst);
    }

    pub(crate) fn hard_input_limit_enabled(&self) -> bool {
        self.hard_input_limit_enabled.load(Ordering::SeqCst)
            && !self.compaction_middleware_disabled.load(Ordering::SeqCst)
    }

    pub fn input_limit_tokens(&self) -> Option<usize> {
        *self
            .input_limit_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn soft_limit_tokens(&self) -> Option<usize> {
        *self
            .soft_limit_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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

    pub fn with_media_hysteresis_slack(self, slack: usize) -> Self {
        self.set_media_hysteresis_slack(slack);
        self
    }

    pub fn set_media_hysteresis_slack(&self, slack: usize) {
        self.media_hysteresis_slack.store(slack, Ordering::SeqCst);
    }

    pub fn media_hysteresis_slack(&self) -> usize {
        self.media_hysteresis_slack.load(Ordering::SeqCst)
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

    /// Bind a reader callback supplying [`Toolkit::revocation_generation`].
    pub fn set_revocation_generation_reader(&self, reader: Option<CatalogGenerationReader>) {
        *self
            .revocation_generation_reader
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = reader;
    }

    /// Attach a [`Toolkit`] whose monotonic `catalog_generation()` and
    /// `revocation_generation()` drive C9 and security-revocation epoch
    /// transitions when active tools change or are revoked.
    pub fn with_toolkit_generation(self, toolkit: &Toolkit) -> Self {
        let gen_toolkit = toolkit.clone();
        self.set_catalog_generation_reader(Some(Arc::new(move || {
            gen_toolkit.catalog_generation()
        })));
        let rev_toolkit = toolkit.clone();
        self.set_revocation_generation_reader(Some(Arc::new(move || {
            rev_toolkit.revocation_generation()
        })));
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

    fn current_revocation_generation(&self) -> Option<u64> {
        let reader = self
            .revocation_generation_reader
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

    /// When enabled, `project()` stages its candidate ledger transition without
    /// mutating the committed baseline or emitting reports until
    /// [`ProjectionCommitMiddleware`] reaches the actual pre-provider boundary.
    pub fn set_staged_commit(&self, staged: bool) {
        self.staged_commit.store(staged, Ordering::SeqCst);
    }

    pub(crate) fn take_staged_projection(&self) -> Option<StagedProjection> {
        self.staged_projection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(crate) fn set_pending_call(&self, pending: PendingCallContext) {
        *self.pending_call.lock().unwrap_or_else(|e| e.into_inner()) = Some(pending);
    }

    pub(crate) fn pending_call(
        &self,
        model_call_id: &str,
        reprojection_attempt: usize,
    ) -> Option<PendingCallContext> {
        let guard = self.pending_call.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .as_ref()
            .filter(|ctx| {
                ctx.model_call_id == model_call_id
                    && ctx.reprojection_attempt == reprojection_attempt
            })
            .cloned()
    }

    pub(crate) fn clear_pending_call_if(&self, model_call_id: &str, reprojection_attempt: usize) {
        let mut guard = self.pending_call.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|ctx| {
            ctx.model_call_id == model_call_id && ctx.reprojection_attempt == reprojection_attempt
        }) {
            *guard = None;
        }
    }

    pub(crate) fn take_pending_call(&self) -> Option<PendingCallContext> {
        self.pending_call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Bind a callback invoked when the provider accepts a request so deferred
    /// loop-guard nudge accounting sees the final post-`S3BudgetGate` tail.
    pub fn set_loop_nudge_accepted_hook(&self, hook: Option<LoopNudgeAcceptedHook>) {
        *self
            .loop_nudge_accepted
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = hook;
    }

    pub(crate) fn commit_pending_call(&self, pending: PendingCallContext) -> CommittedCallContext {
        let on_nudge_accepted = self
            .loop_nudge_accepted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(callback) = on_nudge_accepted {
            callback(&pending.ephemeral_tail, &pending.ephemeral_tail_meta);
        }
        let input_limit = self.input_limit_tokens();
        let soft_limit = self.soft_limit_tokens();
        let hook_summary = self.current_hook_summary();
        let middleware_report = self.current_middleware_report();
        let telemetry = self.current_telemetry_snapshot();
        let loop_counters = self.current_loop_counters();
        let idle_gap_secs = pending
            .staged
            .prev_last_request_at
            .map(|last| pending.staged.now.saturating_duration_since(last).as_secs());
        let model_changed = pending.model_changed;
        let report = {
            let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
            commit_staged_into_ledger(
                &mut ledger,
                pending.staged,
                &pending.rendered_system,
                &pending.tools,
                &pending.messages,
                &pending.ephemeral_tail,
                input_limit,
                soft_limit,
                hook_summary,
                middleware_report,
                telemetry,
                loop_counters,
            )
        };
        *self.last_report.lock().unwrap_or_else(|e| e.into_inner()) = Some(report.clone());
        if report.epoch_switch_reason == Some(EpochSwitchReason::DurableCompaction) {
            self.cache_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset_boundary();
        }
        self.clear_pending_call_if(&pending.model_call_id, pending.reprojection_attempt);
        CommittedCallContext {
            attempt_num: pending.attempt_num,
            s0_tokens: report.s0_estimated_tokens,
            message_count: pending.messages.len(),
            s3_tokens: report.s3_estimated_tokens,
            idle_gap_secs,
            model_changed,
            report,
        }
    }

    /// Discard any staged (uncommitted) projection candidate and uncommitted
    /// pending model-call context without mutating the committed ledger baseline.
    pub fn discard_staged(&self) {
        self.staged_projection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        self.pending_call
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    /// Clear the cached epoch-scoped provider usage anchor (for example after
    /// switching models so the previous model's `prompt_tokens` cannot bias
    /// pressure checks for the new model).
    pub fn clear_epoch_anchor(&self) {
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch_anchor = AnchorState::Cleared;
        if let Some(staged) = self
            .staged_projection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            staged.candidate_ledger.epoch_anchor = AnchorState::Cleared;
        }
    }

    /// Reset all per-session projection state when switching to a different
    /// persisted session so the prior session's ledger, frozen overrides, and
    /// provider usage anchor never bleed into the target session.
    pub fn reset_for_session_switch(&self) {
        self.discard_staged();
        *self.last_report.lock().unwrap_or_else(|e| e.into_inner()) = None;
        *self.telemetry.lock().unwrap_or_else(|e| e.into_inner()) = ContextTelemetry::default();
        *self.cache_tracker.lock().unwrap_or_else(|e| e.into_inner()) =
            loom_session::CacheMissTracker::new();
        self.context_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        ledger.reset(EpochSwitchReason::ExplicitReset);
        ledger.epoch_anchor = AnchorState::SeedFromSession;
        ledger.last_stable_estimated_tokens = 0;
        ledger.last_stable_prefix_len = 0;
    }

    pub(crate) fn finalize_and_notify(&self, report: &ContextReport) {
        *self.last_report.lock().unwrap_or_else(|e| e.into_inner()) = Some(report.clone());
        let events = report_to_protocol_events(report);
        if !events.is_empty() {
            let mut queue = self
                .context_events
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            push_bounded_context_events(&mut queue, events);
        }
        let observers = self
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for observer in observers {
            observer.on_report(report);
        }
    }

    /// Record a provider-reported usage anchor bound strictly to
    /// `anchor.epoch_id` (ignored if the ledger has already moved to a newer
    /// epoch).
    pub fn record_epoch_usage_anchor(&self, anchor: EpochUsageAnchor) {
        let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if ledger.initialized && ledger.epoch_id == anchor.epoch_id {
            ledger.epoch_anchor = AnchorState::Anchored(anchor);
        }
    }

    /// Inspect the active epoch-scoped pressure anchor, preferring the staged
    /// candidate epoch when a projection is in flight (so a microcompact epoch
    /// bump clears the anchor immediately before `CompactionMiddleware` runs).
    pub fn anchor_state_for_pressure(&self) -> AnchorState {
        if let Some(staged) = self
            .staged_projection
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return staged.candidate_ledger.epoch_anchor.clone();
        }
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .epoch_anchor
            .clone()
    }

    /// Compute the unified full-request effective pressure for `request`:
    /// `max(local_estimate(S0 + S1 + S2 + S3), epoch_anchor_usage + delta(S0 + S1 + S2 + S3))`.
    pub fn effective_request_pressure(&self, request: &ModelRequest) -> usize {
        let s0 =
            super::pressure::estimate_s0_rendered_tokens(request.system.as_deref(), &request.tools);
        let (s1, s2) = super::pressure::estimate_s1_s2_tokens(&request.messages);
        let s3 = estimate_messages_tokens(&request.ephemeral_tail);
        let local_full = s0.saturating_add(s1).saturating_add(s2).saturating_add(s3);
        match self.anchor_state_for_pressure() {
            AnchorState::Anchored(anchor) => {
                effective_pressure(local_full, Some(&anchor), s0, &request.messages, s3)
            }
            AnchorState::SeedFromSession | AnchorState::Cleared => local_full,
        }
    }

    /// Record S3 budget-gate statistics onto the current staged projection (or
    /// the last standalone report when staged commit is disabled).
    pub fn record_s3_stats(&self, stats: S3GateStats) {
        if self.staged_commit.load(Ordering::SeqCst) {
            let mut staged = self
                .staged_projection
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(candidate) = staged.as_mut() {
                candidate.s3_stats = Some(stats);
            }
            return;
        }
        let hook_summary = self.current_hook_summary();
        let middleware_report = self.current_middleware_report();
        let mut last = self.last_report.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(report) = last.as_mut() {
            report.s3_estimated_tokens = stats.estimated_tokens;
            report.total_estimated_tokens = report
                .s0_estimated_tokens
                .saturating_add(report.s1_estimated_tokens)
                .saturating_add(report.s2_estimated_tokens)
                .saturating_add(stats.estimated_tokens);
            report.s3_sources = stats.sources;
            report.s3_trimmed_count = stats.trimmed_count;
            report.s3_dropped_count = stats.dropped_count;
            report.hook_summary = hook_summary;
            report.middleware_report = middleware_report;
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
        self.discard_staged();
        self.ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset(reason);
        if let Some(report) = self
            .last_report
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            report.s3_estimated_tokens = 0;
        }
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
        inspect_session_anchors(self.store.as_deref(), &self.session_id)
    }
}

impl RequestProjector for RuntimeRequestProjector {
    fn project(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &ProjectionInput<'_>,
    ) -> Result<Vec<Message>, LoomError> {
        let now = (self.clock)();
        let anchors = self.inspect_session_anchors();
        let entry_ids = align_message_entry_ids(input.messages, &anchors.effective_entries);
        let sys_digest = system_prompt_digest(input.system_prompt);
        let tool_defs = tool_definitions_with_digests(input.tools);
        let tools_digest = tool_schema_digest(input.tools);
        let max_images = self.max_context_images.load(Ordering::SeqCst);
        let media_slack = self.media_hysteresis_slack.load(Ordering::SeqCst);
        let s0_estimated_tokens = estimate_s0_tokens(input.system_prompt, input.tools);
        let compactability_configured = self.tool_compactability_configured.load(Ordering::SeqCst);
        let compactability_map = self
            .tool_compactability
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let is_compactable = |tool_name: &str| -> bool {
            if compactability_configured && let Some(&allowed) = compactability_map.get(tool_name) {
                return allowed;
            }
            if let Some(spec) = input.tool_specs.iter().find(|spec| spec.name == tool_name) {
                return spec.is_result_compactable();
            }
            false
        };
        let current_catalog_gen = self.current_catalog_generation();
        let current_revocation_gen = self.current_revocation_generation();
        let input_limit = self.input_limit_tokens();
        let soft_limit = self.soft_limit_tokens();
        let idle_ttl = *self
            .idle_cache_ttl
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry_id_for_result = |msg_idx: usize, _block_path: &str, _call_id: &str| {
            entry_ids.get(msg_idx).and_then(|id| id.clone())
        };

        // Stage all ledger mutations on a clone so aborted post-projector hooks
        // (`Err`/`Deny`/`Ask`) or proactive compactions never pollute the
        // committed prefix baseline.
        let mut candidate_ledger = self
            .ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let prev_last_request_at = candidate_ledger.last_request_at;
        let ttl_triggered = match (idle_ttl, prev_last_request_at) {
            (Some(ttl), Some(last)) => now.saturating_duration_since(last) >= ttl,
            _ => false,
        };

        let staged_commit = self.staged_commit.load(Ordering::SeqCst);
        let mut epoch_switch_reason: Option<EpochSwitchReason> = None;
        let mut tool_activation_extended = false;

        if !candidate_ledger.initialized {
            let reason = candidate_ledger.pending_switch_reason.take().unwrap_or(
                if input.compaction_attempt > 0 {
                    EpochSwitchReason::DurableCompaction
                } else {
                    EpochSwitchReason::Initial
                },
            );
            if candidate_ledger.epoch_id == 0 {
                candidate_ledger.epoch_id = 1;
            }
            candidate_ledger.epoch_reason = reason;
            candidate_ledger.system_digest = sys_digest.clone();
            candidate_ledger.tool_schema_digest = tools_digest.clone();
            candidate_ledger.exposed_tool_defs = tool_defs;
            candidate_ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
            candidate_ledger.last_leaf_id = anchors.leaf_id;
            candidate_ledger.catalog_generation = current_catalog_gen;
            candidate_ledger.revocation_generation = current_revocation_gen;
            candidate_ledger.frozen_overrides.clear();
            candidate_ledger.last_omitted_media_count = 0;
            if reason == EpochSwitchReason::DurableCompaction {
                candidate_ledger.epoch_anchor = AnchorState::Cleared;
            }
            candidate_ledger.initialized = true;
            epoch_switch_reason = Some(reason);
        } else {
            let branch_switched = candidate_ledger
                .invalidate_if_leaf_diverged(anchors.leaf_id.as_ref(), &anchors.path_ids);
            if branch_switched {
                epoch_switch_reason = Some(EpochSwitchReason::BranchSwitch);
            }

            let compacted = input.compaction_attempt > 0
                || anchors.latest_compaction_id != candidate_ledger.s1_compaction_entry_id;
            if compacted && epoch_switch_reason.is_none() {
                candidate_ledger.bump_epoch(EpochSwitchReason::DurableCompaction);
                epoch_switch_reason = Some(EpochSwitchReason::DurableCompaction);
            }

            // In staged-commit mode, defer S0 (system prompt + tool schema)
            // comparison to `commit_staged_into_ledger` so deterministic
            // `before_provider_request` hooks appending fixed system footers or
            // stable tools compare post-hook against post-hook without thrashing.
            if !staged_commit
                && epoch_switch_reason.is_none()
                && sys_digest != candidate_ledger.system_digest
            {
                candidate_ledger.bump_epoch(EpochSwitchReason::SystemPromptChanged);
                epoch_switch_reason = Some(EpochSwitchReason::SystemPromptChanged);
            }

            if epoch_switch_reason.is_none()
                && let Some(reason) = candidate_ledger
                    .evaluate_catalog_and_revocation(current_catalog_gen, current_revocation_gen)
            {
                epoch_switch_reason = Some(reason);
            }

            if epoch_switch_reason.is_some() {
                candidate_ledger.system_digest = sys_digest.clone();
                candidate_ledger.tool_schema_digest = tools_digest.clone();
                candidate_ledger.exposed_tool_defs = tool_defs;
                candidate_ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                candidate_ledger.last_leaf_id = anchors.leaf_id;
                candidate_ledger.catalog_generation = current_catalog_gen;
                candidate_ledger.revocation_generation = current_revocation_gen;
            } else {
                if !staged_commit {
                    let s0 = candidate_ledger.evaluate_s0(
                        sys_digest.clone(),
                        tools_digest.clone(),
                        tool_defs,
                    );
                    if s0.epoch_bumped {
                        epoch_switch_reason = s0.reason;
                    }
                    tool_activation_extended = s0.tool_activation_extended;
                }
                candidate_ledger.s1_compaction_entry_id = anchors.latest_compaction_id;
                candidate_ledger.last_leaf_id = anchors.leaf_id;
                candidate_ledger.catalog_generation = current_catalog_gen;
                candidate_ledger.revocation_generation = current_revocation_gen;
            }
        }

        let current_s3_tokens = if epoch_switch_reason.is_some() {
            0
        } else {
            self.last_report
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or(0, |report| report.s3_estimated_tokens)
        };
        let tokens_before_mc_est =
            s0_estimated_tokens.saturating_add(estimate_messages_tokens(input.messages));
        let mut compacted_batches = 0usize;
        let mut invalidated_prefix_tokens_est = 0usize;
        // Batch microcompaction: automatic pressure triggers are opt-in
        // (`auto_pressure_enabled == true`) and gated by hysteresis cooldown,
        // `effective_min_savings`, and cache payoff amortization.
        let (mut projected, microcompacted_count) = if epoch_switch_reason.is_some() {
            let local_tokens = s0_estimated_tokens
                .saturating_add(estimate_messages_tokens(input.messages))
                .saturating_add(current_s3_tokens);
            let pressure = effective_pressure(
                local_tokens,
                candidate_ledger
                    .epoch_anchor
                    .active_for_epoch(candidate_ledger.epoch_id),
                s0_estimated_tokens,
                input.messages,
                current_s3_tokens,
            );
            let explicit_microcompact =
                epoch_switch_reason == Some(EpochSwitchReason::Microcompact);
            let eval_input = MicrocompactEvalInput {
                config: &self.microcompact_config,
                ledger: &candidate_ledger,
                messages: input.messages,
                pressure,
                soft_limit,
                input_limit,
                explicit_microcompact,
                ttl_triggered,
                cache_already_invalidated: true,
            };
            let precheck = evaluate_microcompact_precheck(&eval_input);
            let clear_cooldown = precheck.clear_cooldown;
            let allowed_outcome = if precheck.should_attempt {
                let outcome = microcompact_tool_batches_with_positions(
                    input.messages,
                    &self.microcompact_config,
                    is_compactable,
                    entry_id_for_result,
                );
                allow_microcompact_outcome(&eval_input, precheck, &outcome).then_some(outcome)
            } else {
                None
            };
            if clear_cooldown {
                candidate_ledger.microcompact_cooldown_active = false;
            }
            if let Some(outcome) = allowed_outcome {
                compacted_batches = count_compacted_batches(input.messages, &outcome.messages);
                invalidated_prefix_tokens_est = estimate_invalidated_cached_tokens(
                    input.messages,
                    candidate_ledger.last_committed_message_count,
                    outcome.earliest_compacted_msg_idx,
                );
                let overrides =
                    capture_microcompact_overrides(input.messages, &outcome.messages, &entry_ids);
                let count = overrides.len();
                candidate_ledger.frozen_overrides = overrides;
                candidate_ledger.epoch_anchor = AnchorState::Cleared;
                if precheck.is_pressure_trigger || ttl_triggered {
                    candidate_ledger.last_microcompact_batch_count = Some(outcome.batch_count);
                    candidate_ledger.microcompact_cooldown_active = true;
                }
                (outcome.messages, count)
            } else {
                candidate_ledger.frozen_overrides.clear();
                (input.messages.to_vec(), 0)
            }
        } else {
            let mut current = input.messages.to_vec();
            let mut count = apply_frozen_overrides(
                &mut current,
                &candidate_ledger.frozen_overrides,
                &entry_ids,
            );
            let local_tokens = s0_estimated_tokens
                .saturating_add(estimate_messages_tokens(&current))
                .saturating_add(current_s3_tokens);
            let pressure = effective_pressure(
                local_tokens,
                candidate_ledger
                    .epoch_anchor
                    .active_for_epoch(candidate_ledger.epoch_id),
                s0_estimated_tokens,
                &current,
                current_s3_tokens,
            );
            let eval_input = MicrocompactEvalInput {
                config: &self.microcompact_config,
                ledger: &candidate_ledger,
                messages: &current,
                pressure,
                soft_limit,
                input_limit,
                explicit_microcompact: false,
                ttl_triggered,
                cache_already_invalidated: false,
            };
            let precheck = evaluate_microcompact_precheck(&eval_input);
            let clear_cooldown = precheck.clear_cooldown;
            let allowed_outcome = if precheck.should_attempt {
                let outcome = microcompact_tool_batches_with_positions(
                    &current,
                    &self.microcompact_config,
                    is_compactable,
                    entry_id_for_result,
                );
                allow_microcompact_outcome(&eval_input, precheck, &outcome).then_some(outcome)
            } else {
                None
            };
            if clear_cooldown {
                candidate_ledger.microcompact_cooldown_active = false;
            }
            if let Some(outcome) = allowed_outcome {
                compacted_batches = count_compacted_batches(&current, &outcome.messages);
                invalidated_prefix_tokens_est = estimate_invalidated_cached_tokens(
                    &current,
                    candidate_ledger.last_committed_message_count,
                    outcome.earliest_compacted_msg_idx,
                );
                let overrides =
                    capture_microcompact_overrides(input.messages, &outcome.messages, &entry_ids);
                count = overrides.len();
                candidate_ledger.epoch_id = candidate_ledger.epoch_id.saturating_add(1);
                candidate_ledger.epoch_reason = EpochSwitchReason::Microcompact;
                candidate_ledger.epoch_anchor = AnchorState::Cleared;
                candidate_ledger.frozen_overrides = overrides;
                if precheck.is_pressure_trigger || ttl_triggered {
                    candidate_ledger.last_microcompact_batch_count = Some(outcome.batch_count);
                    candidate_ledger.microcompact_cooldown_active = true;
                }
                epoch_switch_reason = Some(EpochSwitchReason::Microcompact);
                current = outcome.messages;
            }
            (current, count)
        };

        // Media capping runs on every attempt with batch hysteresis so single
        // images past `max_context_images` do not bust the cached prefix every
        // turn; piggybacks on already-triggered `Microcompact` epochs.
        let max_images_increased = candidate_ledger
            .last_max_context_images
            .is_some_and(|prev| max_images > prev);
        let prev_omitted = if max_images_increased {
            0
        } else {
            candidate_ledger.last_omitted_media_count
        };
        let force_evict_to_target =
            matches!(epoch_switch_reason, Some(EpochSwitchReason::Microcompact));
        let omitted_media_count = limit_context_media_with_hysteresis(
            &mut projected,
            max_images,
            media_slack,
            prev_omitted,
            force_evict_to_target,
        );
        candidate_ledger.last_max_context_images = Some(max_images);

        // Apply the session ProvenanceFormatter to explicitly untrusted S2
        // messages before prefix hashing so stability and S2 token estimates
        // reflect the actual formatted bytes.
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
                    record_newly_formatted_s2_digests(&before, message, &mut formatted_s2_digests);
                }
            }
        }
        *self
            .last_formatted_s2_digests
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = formatted_s2_digests;

        let staged = StagedProjection {
            candidate_ledger,
            epoch_switch_reason,
            tool_activation_extended,
            microcompacted_count,
            omitted_media_count,
            now,
            ttl_triggered,
            prev_last_request_at,
            tokens_before_mc_est,
            compacted_batches,
            invalidated_prefix_tokens_est,
            model: None,
            s3_stats: None,
        };

        if self.staged_commit.load(Ordering::SeqCst) {
            // A fresh projection always supersedes any prior uncommitted call
            // context (including standalone `Agent` runs reusing a call id).
            self.pending_call
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            *self
                .staged_projection
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(staged);
        } else {
            let rendered_system = input.system_prompt.render();
            let input_limit = self.input_limit_tokens();
            let hook_summary = self.current_hook_summary();
            let middleware_report = self.current_middleware_report();
            let telemetry = self.current_telemetry_snapshot();
            let loop_counters = self.current_loop_counters();
            let report = {
                let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
                commit_staged_into_ledger(
                    &mut ledger,
                    staged,
                    &rendered_system,
                    input.tools,
                    &projected,
                    &[],
                    input_limit,
                    soft_limit,
                    hook_summary,
                    middleware_report,
                    telemetry,
                    loop_counters,
                )
            };
            self.finalize_and_notify(&report);
        }

        Ok(projected)
    }
}
