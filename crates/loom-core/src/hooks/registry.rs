use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::Either;
use serde::{Deserialize, Serialize};

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, ErrorPhase, LoomError};
use crate::execution::ReadonlyContext;
use crate::guard::guarded;
use crate::loadout::ToolLoadout;
use crate::message::{AgentInput, Message, ToolResult};
use crate::provider::ModelRequest;

use super::audit::{DispatchChannel, HookAuditRecord, HookAuditState, HookDispatchSummary};
use super::catalog::{HookDispatchKind, HookEvent, HookFailurePolicy, HookPoint};
use super::decisions::{
    ContextItem, ContextTransform, InputClaimed, ModelSelectionAction, ModelSelectionContext,
    PromptSections, ProviderHeaderContext, RequestContext, ToolCallPayload, ToolGate,
    ToolResultAction, TurnEndAction, Verdict,
};
use super::matcher::HookMatcher;

#[async_trait]
pub trait Hook: Send + Sync {
    async fn transform_input(
        &self,
        _ctx: &ReadonlyContext,
        _input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    /// Claim user input after `input.transform` so it is acknowledged without
    /// calling the model. First `Some(claimed)` wins.
    async fn claim_input(
        &self,
        _ctx: &ReadonlyContext,
        _input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        Ok(None)
    }

    async fn transform_context(
        &self,
        _ctx: &ReadonlyContext,
        _context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    /// Supply extra request-only context placed into
    /// [`ModelRequest::ephemeral_tail`] (S3) after `transform_context`.
    async fn request_context(
        &self,
        _ctx: &ReadonlyContext,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(Vec::new())
    }

    /// Rewrite the model-visible copy of the messages after `transform_context`
    /// and before the provider request is built.
    async fn convert_to_llm(
        &self,
        _ctx: &ReadonlyContext,
        _messages: &mut Vec<Message>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn before_provider_request(
        &self,
        _ctx: &ReadonlyContext,
        _request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        Ok(Verdict::Continue)
    }

    async fn after_provider_response(
        &self,
        _ctx: &ReadonlyContext,
        _message: &mut Message,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    /// Unified typed `tool.before` gate hook.
    async fn before_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        Ok(ToolGate::Allow)
    }

    /// Unified typed `tool.after` hook.
    async fn after_tool_call(
        &self,
        _ctx: &ReadonlyContext,
        _call: &ToolCallPayload,
        _result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        Ok(ToolResultAction::Continue)
    }

    /// Actionable `turn.end` hook (`Transform`, `FailOpen`, quarantine-eligible).
    /// May append durable provenance-tagged items and request a bounded
    /// `ForceContinue`.
    async fn on_turn_end(
        &self,
        _ctx: &ReadonlyContext,
        _turn: usize,
        _continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        Ok(TurnEndAction::default())
    }

    /// `run.before_settle` hook (`Claim`, `FailOpen`, quarantine-eligible).
    /// Invoked right before the loop settles as `Completed`.
    async fn before_settle(
        &self,
        _ctx: &ReadonlyContext,
        _continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        Ok(None)
    }

    /// `compact.before` gate hook (`FailClosed`). Returning `Verdict::Deny`
    /// cancels the compaction cleanly without failing the run.
    async fn compact_before(
        &self,
        _ctx: &ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        Ok(Verdict::Continue)
    }

    /// `compact.summary` claim hook (`FailOpen`, quarantine-eligible). The
    /// first `Some(summary)` replaces the default LLM summarizer.
    async fn compact_summary(
        &self,
        _ctx: &ReadonlyContext,
        _messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        Ok(None)
    }

    /// Mutate the per-turn tool loadout. Errors fail closed.
    async fn tool_loadout(
        &self,
        _ctx: &ReadonlyContext,
        _loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_system_prompt(
        &self,
        _ctx: &ReadonlyContext,
        _sections: &mut PromptSections,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    fn has_model_selection_hook(&self, _thinking: bool) -> bool {
        false
    }

    async fn model_select(
        &self,
        _ctx: &ReadonlyContext,
        _selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        Ok(ModelSelectionAction::Continue)
    }

    async fn thinking_select(
        &self,
        _ctx: &ReadonlyContext,
        _selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        Ok(ModelSelectionAction::Continue)
    }

    async fn provider_headers(
        &self,
        _ctx: &ReadonlyContext,
        _context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        Ok(Vec::new())
    }

    async fn on_event(&self, _ctx: &ReadonlyContext, _event: &HookEvent) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Dispatch channel target for a [`HookRegistration`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookDispatchTarget {
    /// Matches both primary typed hook methods and `on_event` notifications
    /// compatible with [`HookRegistration::point`].
    #[default]
    Any,
    /// Matches only primary typed hook methods (`on_turn_end`,
    /// `on_system_prompt`, `before_tool_call`, etc.), never `on_event`.
    PointOnly,
    /// Matches only lifecycle notification (`on_event`) dispatch, never typed
    /// `Transform`/`Gate`/`Claim` methods — including when pinned to an
    /// overlapping point such as `HookPoint::PromptAssemble` or
    /// `HookPoint::TurnEnd`.
    NotifyOnly,
}

impl HookDispatchTarget {
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Any)
    }
}

/// Registration metadata controlling ordering, one-shot execution, timeout,
/// point filtering, host-evaluated matcher, dispatch target, and bulk scope
/// revocation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookRegistration {
    pub name: String,
    pub stage: i32,
    pub once: bool,
    pub timeout: Option<Duration>,
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point: Option<HookPoint>,
    #[serde(default, skip_serializing_if = "HookDispatchTarget::is_default")]
    pub target: HookDispatchTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<HookMatcher>,
}

impl HookRegistration {
    pub const STAGE_EARLY: i32 = -100;
    pub const STAGE_DEFAULT: i32 = 0;
    pub const STAGE_LATE: i32 = 100;
    pub const STAGE_FINAL: i32 = i32::MAX;

    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            stage: Self::STAGE_DEFAULT,
            once: false,
            timeout: None,
            scope: None,
            point: None,
            target: HookDispatchTarget::Any,
            matcher: None,
        }
    }

    pub fn with_stage(mut self, stage: i32) -> Self {
        self.stage = stage;
        self
    }

    pub fn with_once(mut self, once: bool) -> Self {
        self.once = once;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    /// Pin this registration to `point` on its primary dispatch channel
    /// (`NotifyOnly` for `Notify` points; `PointOnly` for `Transform`/`Gate`/`Claim`
    /// points so actionable registrations never run on `on_event` notifications
    /// or lose `once` to them).
    pub fn with_point(mut self, point: HookPoint) -> Self {
        self.point = Some(point);
        self.target = if matches!(point.dispatch_kind(), HookDispatchKind::Notify) {
            HookDispatchTarget::NotifyOnly
        } else {
            HookDispatchTarget::PointOnly
        };
        self
    }

    /// Pin this registration to `on_event` notification dispatch for `point`
    /// (including `HookPoint::PromptAssemble` for `SystemPromptAssembled` and
    /// `HookPoint::TurnEnd` for `HookEvent::TurnEnd`), never invoking typed
    /// `Transform`/`Gate`/`Claim` methods.
    pub fn with_notify_point(mut self, point: HookPoint) -> Self {
        self.point = Some(point);
        self.target = HookDispatchTarget::NotifyOnly;
        self
    }

    /// Restrict this registration to `on_event` lifecycle notifications only,
    /// without pinning to a single point.
    pub fn with_notify_only(mut self) -> Self {
        self.target = HookDispatchTarget::NotifyOnly;
        self
    }

    pub fn with_target(mut self, target: HookDispatchTarget) -> Self {
        self.target = target;
        self
    }

    pub fn with_matcher(mut self, matcher: HookMatcher) -> Self {
        self.matcher = if matcher.is_empty() {
            None
        } else {
            Some(matcher)
        };
        self
    }
}

impl Default for HookRegistration {
    fn default() -> Self {
        Self::new("hook")
    }
}

pub(super) struct RegisteredHook {
    pub(crate) id: u64,
    pub(crate) registration: HookRegistration,
    pub(crate) seq: u64,
    pub(crate) hook: Arc<dyn Hook>,
    consumed: AtomicBool,
    revoked: Arc<AtomicBool>,
}

impl RegisteredHook {
    fn try_consume_once(&self) -> bool {
        if !self.registration.once {
            return true;
        }
        !self.consumed.swap(true, Ordering::AcqRel)
    }

    fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }
}

pub(super) struct RegistryInner {
    next_id: Arc<AtomicU64>,
    next_seq: Arc<AtomicU64>,
    entries: Mutex<Vec<Arc<RegisteredHook>>>,
    plan: RwLock<Arc<[Arc<RegisteredHook>]>>,
    audit: Arc<Mutex<HookAuditState>>,
}

impl RegistryInner {
    fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            next_seq: Arc::new(AtomicU64::new(1)),
            entries: Mutex::new(Vec::new()),
            plan: RwLock::new(Arc::from([])),
            audit: Arc::new(Mutex::new(HookAuditState::default())),
        }
    }

    fn clone_isolated(&self) -> Self {
        let entries_vec = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let plan_snapshot = self.snapshot();
        Self {
            next_id: Arc::clone(&self.next_id),
            next_seq: Arc::clone(&self.next_seq),
            entries: Mutex::new(entries_vec),
            plan: RwLock::new(plan_snapshot),
            audit: Arc::clone(&self.audit),
        }
    }

    fn rebuild_plan(&self, entries: &[Arc<RegisteredHook>]) {
        let mut sorted: Vec<Arc<RegisteredHook>> = entries.to_vec();
        sorted.sort_by_key(|entry| (entry.registration.stage, entry.seq));
        let snapshot: Arc<[Arc<RegisteredHook>]> = Arc::from(sorted);
        *self.plan.write().unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    pub(super) fn snapshot(&self) -> Arc<[Arc<RegisteredHook>]> {
        Arc::clone(&*self.plan.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn revoke_id(&self, id: u64) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = entries.len();
        entries.retain(|entry| {
            if entry.id == id {
                entry.revoked.store(true, Ordering::Release);
                false
            } else {
                true
            }
        });
        let removed = entries.len() != before;
        if removed {
            self.rebuild_plan(&entries);
        }
        removed
    }

    fn revoke_scope(&self, scope: &str) -> usize {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let before = entries.len();
        entries.retain(|entry| {
            if entry.registration.scope.as_deref() == Some(scope) {
                entry.revoked.store(true, Ordering::Release);
                false
            } else {
                true
            }
        });
        let removed = before - entries.len();
        if removed > 0 {
            self.rebuild_plan(&entries);
        }
        removed
    }

    pub(super) fn lock_audit(&self) -> std::sync::MutexGuard<'_, HookAuditState> {
        self.audit.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Idempotent handle returned by [`HookRegistry::register`].
#[derive(Clone)]
pub struct HookSubscription {
    id: u64,
    revoked: Arc<AtomicBool>,
    pub(super) inner: Arc<RegistryInner>,
}

impl HookSubscription {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    /// Revoke this registration idempotently. Returns `true` the first time.
    pub fn revoke(&self) -> bool {
        if self.revoked.swap(true, Ordering::AcqRel) {
            return false;
        }
        self.inner.revoke_id(self.id)
    }
}

enum CallOutcome<T> {
    Ok(T),
    HookError(LoomError),
    Timeout(LoomError),
    Panic(LoomError),
    Cancelled,
}

async fn run_with_budget<T>(
    point: HookPoint,
    event_name: Option<&str>,
    timeout: Option<Duration>,
    cancel: &CancellationToken,
    fut: impl Future<Output = Result<T, LoomError>>,
) -> CallOutcome<T> {
    if cancel.is_cancelled() {
        return CallOutcome::Cancelled;
    }
    let guarded_fut = guarded(ErrorPhase::Hook, "hook", fut);
    futures::pin_mut!(guarded_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match timeout {
        Some(limit) => {
            let delay = futures_timer::Delay::new(limit);
            futures::pin_mut!(delay);
            match futures::future::select(futures::future::select(guarded_fut, delay), cancel_fut)
                .await
            {
                Either::Right(_) => CallOutcome::Cancelled,
                Either::Left((Either::Right(_), _)) => {
                    if cancel.is_cancelled() {
                        CallOutcome::Cancelled
                    } else {
                        let message = match event_name {
                            Some(ev) => format!(
                                "notify hook `{ev}` timed out after {}ms",
                                limit.as_millis()
                            ),
                            None => format!(
                                "hook `{}` timed out after {}ms",
                                point.as_str(),
                                limit.as_millis()
                            ),
                        };
                        CallOutcome::Timeout(
                            LoomError::new(ErrorKind::Timeout, message)
                                .with_retryable(false)
                                .with_phase(ErrorPhase::Hook),
                        )
                    }
                }
                Either::Left((Either::Left((Ok(Ok(value)), _)), _)) => CallOutcome::Ok(value),
                Either::Left((Either::Left((Ok(Err(error)), _)), _)) => {
                    if cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
                        CallOutcome::Cancelled
                    } else {
                        CallOutcome::HookError(error)
                    }
                }
                Either::Left((Either::Left((Err(panic_err), _)), _)) => {
                    CallOutcome::Panic(panic_err)
                }
            }
        }
        None => match futures::future::select(guarded_fut, cancel_fut).await {
            Either::Right(_) => CallOutcome::Cancelled,
            Either::Left((Ok(Ok(value)), _)) => CallOutcome::Ok(value),
            Either::Left((Ok(Err(error)), _)) => {
                if cancel.is_cancelled() || error.kind == ErrorKind::Cancelled {
                    CallOutcome::Cancelled
                } else {
                    CallOutcome::HookError(error)
                }
            }
            Either::Left((Err(panic_err), _)) => CallOutcome::Panic(panic_err),
        },
    }
}

pub(super) fn apply_selection_action(
    selection: &mut ModelSelectionContext,
    action: ModelSelectionAction,
) -> Result<(), LoomError> {
    match action {
        ModelSelectionAction::Continue => Ok(()),
        ModelSelectionAction::Replace {
            provider,
            model,
            params,
        } => {
            if let Some(provider) = provider {
                selection.provider = provider;
            }
            if let Some(model) = model {
                selection.model = model;
            }
            if let Some(params) = params {
                selection.params = params;
            }
            Ok(())
        }
        ModelSelectionAction::Reject(reason) => Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("model selection rejected: {reason}"),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)),
    }
}

/// Ordered hook registry backed by immutable snapshot dispatch plans,
/// strike-count quarantine for `FailOpen` points, and payload-free auditing.
///
/// Cloning isolates the registration list (so callers deriving a child
/// registry can add hooks without mutating the parent) while sharing audit
/// records, dispatch summary, quarantine state, and subscription revocation.
pub struct HookRegistry {
    pub(super) inner: Arc<RegistryInner>,
}

impl Clone for HookRegistry {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::new(self.inner.clone_isolated()),
        }
    }
}

impl Default for HookRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl HookRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RegistryInner::new()),
        }
    }

    pub fn add(&mut self, hook: Arc<dyn Hook>) {
        let _ = self.register(hook, HookRegistration::default());
    }

    pub fn add_with_registration(&mut self, hook: Arc<dyn Hook>, registration: HookRegistration) {
        let _ = self.register(hook, registration);
    }

    pub fn with(mut self, hook: Arc<dyn Hook>) -> Self {
        self.add(hook);
        self
    }

    pub fn register(
        &self,
        hook: Arc<dyn Hook>,
        registration: HookRegistration,
    ) -> HookSubscription {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        let revoked = Arc::new(AtomicBool::new(false));
        let entry = Arc::new(RegisteredHook {
            id,
            registration,
            seq,
            hook,
            consumed: AtomicBool::new(false),
            revoked: Arc::clone(&revoked),
        });
        let mut entries = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push(entry);
        self.inner.rebuild_plan(&entries);
        drop(entries);
        HookSubscription {
            id,
            revoked,
            inner: Arc::clone(&self.inner),
        }
    }

    pub fn revoke_scope(&self, scope: &str) -> usize {
        self.inner.revoke_scope(scope)
    }

    pub fn is_empty(&self) -> bool {
        self.inner.snapshot().is_empty()
    }

    pub fn len(&self) -> usize {
        self.inner.snapshot().len()
    }

    /// Snapshot of registered hooks in deterministic `(stage, seq)` order.
    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        self.inner
            .snapshot()
            .iter()
            .map(|entry| Arc::clone(&entry.hook))
            .collect()
    }

    pub fn dispatch_summary(&self) -> HookDispatchSummary {
        self.inner.lock_audit().summary.clone()
    }

    /// Returns a weak-backed reader for [`HookDispatchSummary`] that avoids
    /// creating reference cycles with hooks holding back-references to observers.
    pub fn weak_summary_reader(
        &self,
    ) -> impl Fn() -> Option<HookDispatchSummary> + Send + Sync + 'static {
        let weak = Arc::downgrade(&self.inner);
        move || {
            weak.upgrade()
                .map(|inner| inner.lock_audit().summary.clone())
        }
    }

    pub fn audit_records(&self) -> Vec<HookAuditRecord> {
        self.inner.lock_audit().records()
    }

    pub fn is_quarantined(&self, subscription: &HookSubscription, point: HookPoint) -> bool {
        self.inner
            .lock_audit()
            .is_quarantined(subscription.id(), point)
    }

    /// Returns `true` when `subscription` has been quarantined for `on_event`
    /// notification dispatch of `event` (including shadow notify channels for
    /// `SystemPromptAssembled` and `TurnEnd`).
    pub fn is_event_quarantined(&self, subscription: &HookSubscription, event: &HookEvent) -> bool {
        self.is_notify_quarantined(subscription, event.point())
    }

    /// Returns `true` when `subscription` has been quarantined on the `Notify`
    /// dispatch channel associated with `point`.
    pub fn is_notify_quarantined(&self, subscription: &HookSubscription, point: HookPoint) -> bool {
        self.inner
            .lock_audit()
            .is_quarantined_channel(subscription.id(), DispatchChannel::for_notify(point))
    }

    pub fn record_continuation_cap_refusal(&self) {
        self.inner.lock_audit().record_continuation_cap_refusal();
    }

    pub fn record_settle_rejection(&self, point: HookPoint, reason: &str) {
        self.inner
            .lock_audit()
            .record_settle_rejection(point, reason);
    }

    fn effective_timeout(entry: &RegisteredHook, channel: DispatchChannel) -> Option<Duration> {
        entry
            .registration
            .timeout
            .or(Some(channel.default_timeout()))
    }

    pub(super) fn should_dispatch(&self, entry: &RegisteredHook, point: HookPoint) -> bool {
        if !self.should_dispatch_ignoring_once(entry, point) {
            return false;
        }
        entry.try_consume_once()
    }

    pub(super) fn should_dispatch_tool(
        &self,
        entry: &RegisteredHook,
        point: HookPoint,
        payload: &ToolCallPayload,
    ) -> bool {
        if !self.should_dispatch_ignoring_once(entry, point) {
            return false;
        }
        if let Some(matcher) = &entry.registration.matcher
            && !matcher.matches_payload(payload)
        {
            return false;
        }
        entry.try_consume_once()
    }

    pub(super) fn should_dispatch_ignoring_once(
        &self,
        entry: &RegisteredHook,
        point: HookPoint,
    ) -> bool {
        if entry.is_revoked() {
            return false;
        }
        if entry.registration.target == HookDispatchTarget::NotifyOnly {
            return false;
        }
        // Filter by declared point before consuming `once` so non-matching
        // points never burn a one-shot hook registration.
        if let Some(expected) = entry.registration.point
            && expected != point
        {
            return false;
        }
        !self
            .inner
            .lock_audit()
            .is_quarantined_channel(entry.id, DispatchChannel::for_point(point))
    }

    pub(super) fn should_dispatch_notify(&self, entry: &RegisteredHook, event: &HookEvent) -> bool {
        if entry.is_revoked() {
            return false;
        }
        if entry.registration.target == HookDispatchTarget::PointOnly {
            return false;
        }
        let point = event.point();
        if let Some(expected) = entry.registration.point
            && expected != point
        {
            return false;
        }
        if let Some(matcher) = &entry.registration.matcher
            && !matcher.matches_event(event)
        {
            return false;
        }
        let channel = DispatchChannel::for_notify(point);
        if self
            .inner
            .lock_audit()
            .is_quarantined_channel(entry.id, channel)
        {
            return false;
        }
        entry.try_consume_once()
    }

    /// Execute one primary typed hook call applying point failure policy,
    /// strike tracking, quarantine, and cancellation. Returns `Ok(Some(value))`
    /// on success, `Ok(None)` when swallowed under `FailOpen`, or `Err(error)`
    /// on `FailClosed` failure, panic, or cancellation.
    pub(super) async fn call_entry<T>(
        &self,
        entry: &RegisteredHook,
        point: HookPoint,
        cancel: &CancellationToken,
        fut: impl Future<Output = Result<T, LoomError>>,
    ) -> Result<Option<T>, LoomError> {
        self.call_channel(entry, DispatchChannel::for_point(point), None, cancel, fut)
            .await
    }

    /// Execute one lifecycle notification (`on_event`) call with unconditional
    /// `Notify` / `FailOpen` policy and isolated quarantine tracking so
    /// notifications sharing a `Transform` catalog point never inherit
    /// `FailClosed` or corrupt the actionable point's strike state.
    pub(super) async fn call_notify_entry(
        &self,
        entry: &RegisteredHook,
        event: &HookEvent,
        cancel: &CancellationToken,
        fut: impl Future<Output = Result<(), LoomError>>,
    ) -> Result<Option<()>, LoomError> {
        self.call_channel(
            entry,
            DispatchChannel::for_notify(event.point()),
            Some(event.event_name()),
            cancel,
            fut,
        )
        .await
    }

    async fn call_channel<T>(
        &self,
        entry: &RegisteredHook,
        channel: DispatchChannel,
        event_name: Option<&str>,
        cancel: &CancellationToken,
        fut: impl Future<Output = Result<T, LoomError>>,
    ) -> Result<Option<T>, LoomError> {
        let point = channel.point();
        {
            let mut audit = self.inner.lock_audit();
            audit.record_dispatch(channel, event_name);
        }
        let timeout = Self::effective_timeout(entry, channel);
        match run_with_budget(point, event_name, timeout, cancel, fut).await {
            CallOutcome::Ok(value) => {
                self.inner.lock_audit().record_success(entry.id, channel);
                Ok(Some(value))
            }
            CallOutcome::Cancelled => {
                self.inner.lock_audit().record_cancellation(
                    channel,
                    event_name,
                    &entry.registration.name,
                );
                Err(LoomError::cancel())
            }
            CallOutcome::Panic(err) => {
                self.inner.lock_audit().record_audit_channel(
                    channel,
                    event_name,
                    &entry.registration.name,
                    "panic",
                    Some(err.message.clone()),
                    None,
                );
                Err(err)
            }
            CallOutcome::Timeout(err) => {
                self.inner.lock_audit().record_failure(
                    entry.id,
                    &entry.registration.name,
                    channel,
                    event_name,
                    true,
                    &err.message,
                );
                if matches!(channel.failure_policy(), HookFailurePolicy::FailOpen) {
                    Ok(None)
                } else {
                    Err(err)
                }
            }
            CallOutcome::HookError(err) => {
                self.inner.lock_audit().record_failure(
                    entry.id,
                    &entry.registration.name,
                    channel,
                    event_name,
                    false,
                    &err.message,
                );
                if matches!(channel.failure_policy(), HookFailurePolicy::FailOpen) {
                    Ok(None)
                } else {
                    Err(err)
                }
            }
        }
    }
}
