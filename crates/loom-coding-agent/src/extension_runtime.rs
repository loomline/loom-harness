//! Shared extension runtime state: input admission, state updates, wake
//! queueing, auxiliary model jobs, and execution scope helpers.

mod control;
mod extension_jobs;
mod guard;
mod nested;
mod sinks;
#[cfg(test)]
mod tests;
mod ui_descriptors;

pub(crate) use control::SessionControlRequest;
pub(crate) use guard::{TurnActiveGuard, spawn_detached};
pub(crate) use nested::NestedAgentSlot;
#[cfg(feature = "scripting")]
use nested::NestedToolSink;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use loom_app_server::WakeInput;
use loom_core::{
    Agent, AgentInput, CancellationToken, ContentBlock, ContextTrust, ErrorKind, LoomError,
    Message, MessageProvenance, NestedToolCallRecord, NestedToolTracker, Role,
};
use loom_ext::{
    BackgroundWorkSummary, ExecutionScope, Generation, InputDelivery, InputOutcome, InputRefusal,
    InputVisibility, JobInfo, ModelCompleteRequest, RuntimeInputRequest,
};
use loom_protocol::ExtensionStateSnapshot as ProtocolStateSnapshot;
#[cfg(any(feature = "scripting", test))]
use loom_session::ExtensionStateLevel as SessionLevel;
use loom_session::{EntryKind, SessionStore};
use serde_json::Value;

use crate::config::ExtensionRuntimeSettings;

pub(crate) use extension_jobs::ModelRuntimeContext;

type EventEmitter = Arc<dyn Fn(loom_ext::ExtensionEvent) + Send + Sync>;

/// One appended extension state entry awaiting protocol delivery.
#[derive(Debug, Clone)]
pub(crate) struct StateUpdate {
    pub snapshot: ProtocolStateSnapshot,
}

/// Receipt for an admitted or refused input request on one branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Receipt {
    pub outcome: InputOutcome,
    pub reason: Option<InputRefusal>,
    pub branch_leaf: Option<String>,
}

/// Stable admission result returned to the caller/emitter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AdmissionResult {
    pub outcome: InputOutcome,
    pub reason: Option<InputRefusal>,
    pub wake: bool,
}

impl AdmissionResult {
    fn refused(reason: InputRefusal) -> Self {
        Self {
            outcome: InputOutcome::Refused,
            reason: Some(reason),
            wake: false,
        }
    }
}

struct PendingRequest {
    request_id: String,
    extension_id: String,
    generation: Generation,
    request: RuntimeInputRequest,
}

struct ExtensionWakeEntry {
    input: AgentInput,
    trigger: String,
    queue_only: bool,
}

struct TakenWake {
    input: AgentInput,
    trigger: String,
}

struct SteerTarget {
    agent: Agent,
}

struct RuntimeState {
    receipts: HashMap<(String, String), Receipt>,
    consecutive_extension_turns: u32,
    interrupted: bool,
    turn_active: bool,
    steerable: bool,
    plan_mode: bool,
    last_trigger: String,
    wake_queue: VecDeque<ExtensionWakeEntry>,
    taken_wakes: VecDeque<TakenWake>,
    steered_messages: VecDeque<Message>,
}

impl RuntimeState {
    fn new() -> Self {
        Self {
            receipts: HashMap::new(),
            consecutive_extension_turns: 0,
            interrupted: false,
            turn_active: false,
            steerable: false,
            plan_mode: false,
            last_trigger: "user".to_string(),
            wake_queue: VecDeque::new(),
            taken_wakes: VecDeque::new(),
            steered_messages: VecDeque::new(),
        }
    }
}

struct RuntimeInner {
    store: Arc<dyn SessionStore>,
    session_id: Arc<Mutex<String>>,
    settings: ExtensionRuntimeSettings,
    configs: RwLock<std::collections::BTreeMap<String, Value>>,
    snapshot: RwLock<Option<Arc<loom_ext::ExtensionSnapshot>>>,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    emitter: Mutex<Option<EventEmitter>>,
    state: Mutex<RuntimeState>,
    pending_requests: Mutex<VecDeque<PendingRequest>>,
    session_control_requests: Mutex<VecDeque<SessionControlRequest>>,
    active_cancel: Mutex<Option<CancellationToken>>,
    state_updates: Mutex<Vec<StateUpdate>>,
    local_user_pending: Arc<AtomicBool>,
    shared_user_pending: Mutex<Option<Arc<AtomicBool>>>,
    steer_target: Mutex<Option<SteerTarget>>,
    model_context: RwLock<Option<ModelRuntimeContext>>,
    background_source: RwLock<Option<Arc<dyn Fn() -> BackgroundWorkSummary + Send + Sync>>>,
    root_scope: RwLock<Option<ExecutionScope>>,
    jobs: Mutex<HashMap<String, extension_jobs::JobEntry>>,
    job_records: Mutex<extension_jobs::JobRecords>,
    next_request_id: AtomicU64,
    next_job_id: AtomicU64,
    shutdown: AtomicBool,
    nested_tracker: Mutex<NestedToolTracker>,
    nested_agent: NestedAgentSlot,
    ui_descriptors: ui_descriptors::UiDescriptorState,
    /// Host runtime captured when the session was constructed. Extension
    /// callbacks run on the Lua actor thread, whose own runtime has no timer
    /// reactor, so detached work must use the host runtime when one exists.
    host_handle: Option<tokio::runtime::Handle>,
}

/// Cloneable handle to the session's extension runtime.
#[derive(Clone)]
pub(crate) struct ExtensionRuntime {
    inner: Arc<RuntimeInner>,
}

impl std::fmt::Debug for ExtensionRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionRuntime")
            .field("session_id", &self.session_id())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn input_is_empty(input: &AgentInput) -> bool {
    input.content.is_empty()
        || input.content.iter().all(|block| match block {
            ContentBlock::Text { text } => text.trim().is_empty(),
            _ => false,
        })
}

fn to_session_visibility(visibility: InputVisibility) -> loom_session::ExtensionInputVisibility {
    match visibility {
        InputVisibility::User => loom_session::ExtensionInputVisibility::User,
        InputVisibility::ModelOnly => loom_session::ExtensionInputVisibility::ModelOnly,
    }
}

#[cfg(any(feature = "scripting", test))]
pub(crate) fn to_session_status(
    status: Option<loom_ext::ExtensionStateStatus>,
) -> Option<loom_session::ExtensionStateStatus> {
    status.map(|status| loom_session::ExtensionStateStatus {
        text: status.text,
        level: match status.level {
            loom_ext::ExtensionStateLevel::Info => SessionLevel::Info,
            loom_ext::ExtensionStateLevel::Warning => SessionLevel::Warning,
            loom_ext::ExtensionStateLevel::Error => SessionLevel::Error,
            loom_ext::ExtensionStateLevel::Success => SessionLevel::Success,
        },
    })
}

#[cfg(any(feature = "scripting", test))]
pub(crate) fn to_extension_status(
    status: Option<loom_session::ExtensionStateStatus>,
) -> Option<loom_ext::ExtensionStateStatus> {
    status.map(|status| loom_ext::ExtensionStateStatus {
        text: status.text,
        level: match status.level {
            SessionLevel::Info => loom_ext::ExtensionStateLevel::Info,
            SessionLevel::Warning => loom_ext::ExtensionStateLevel::Warning,
            SessionLevel::Error => loom_ext::ExtensionStateLevel::Error,
            SessionLevel::Success => loom_ext::ExtensionStateLevel::Success,
        },
    })
}

#[cfg(any(feature = "scripting", test))]
pub(crate) fn to_protocol_snapshot(
    snapshot: loom_session::ExtensionStateSnapshot,
) -> ProtocolStateSnapshot {
    ProtocolStateSnapshot {
        extension: snapshot.extension,
        key: snapshot.key,
        revision: snapshot.revision,
        value: snapshot.value,
        status: snapshot
            .status
            .map(|status| loom_protocol::ExtensionStateStatus {
                text: status.text,
                level: match status.level {
                    SessionLevel::Info => loom_protocol::ExtensionStateLevel::Info,
                    SessionLevel::Warning => loom_protocol::ExtensionStateLevel::Warning,
                    SessionLevel::Error => loom_protocol::ExtensionStateLevel::Error,
                    SessionLevel::Success => loom_protocol::ExtensionStateLevel::Success,
                },
            }),
    }
}

impl ExtensionRuntime {
    pub(crate) fn new(
        store: Arc<dyn SessionStore>,
        session_id: Arc<Mutex<String>>,
        settings: ExtensionRuntimeSettings,
    ) -> Self {
        let runtime = Self {
            inner: Arc::new(RuntimeInner {
                store,
                session_id,
                settings,
                configs: RwLock::new(std::collections::BTreeMap::new()),
                snapshot: RwLock::new(None),
                waker: Mutex::new(None),
                emitter: Mutex::new(None),
                state: Mutex::new(RuntimeState::new()),
                pending_requests: Mutex::new(VecDeque::new()),
                session_control_requests: Mutex::new(VecDeque::new()),
                active_cancel: Mutex::new(None),
                state_updates: Mutex::new(Vec::new()),
                local_user_pending: Arc::new(AtomicBool::new(false)),
                shared_user_pending: Mutex::new(None),
                steer_target: Mutex::new(None),
                model_context: RwLock::new(None),
                background_source: RwLock::new(None),
                root_scope: RwLock::new(None),
                jobs: Mutex::new(HashMap::new()),
                job_records: Mutex::new(Default::default()),
                next_request_id: AtomicU64::new(0),
                next_job_id: AtomicU64::new(0),
                shutdown: AtomicBool::new(false),
                nested_tracker: Mutex::new(NestedToolTracker::new()),
                nested_agent: Arc::new(Mutex::new(None)),
                ui_descriptors: ui_descriptors::UiDescriptorState::new(),
                host_handle: tokio::runtime::Handle::try_current().ok(),
            }),
        };
        let _ = extension_jobs::recover_abandoned(&runtime);
        runtime
    }

    pub(crate) fn session_id(&self) -> String {
        lock(&self.inner.session_id).clone()
    }

    /// Spawn detached host work on the captured host runtime when available.
    pub(crate) fn spawn<F>(&self, future: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(handle) = &self.inner.host_handle {
            handle.spawn(future);
        } else {
            spawn_detached(future);
        }
    }

    pub(crate) fn local_user_pending_flag(&self) -> Arc<AtomicBool> {
        self.inner.local_user_pending.clone()
    }

    pub(crate) fn set_configs(&self, configs: std::collections::BTreeMap<String, Value>) {
        *self
            .inner
            .configs
            .write()
            .unwrap_or_else(|e| e.into_inner()) = configs;
    }

    #[cfg(any(feature = "scripting", test))]
    pub(crate) fn set_snapshot(&self, snapshot: Option<Arc<loom_ext::ExtensionSnapshot>>) {
        *self
            .inner
            .snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = snapshot;
    }

    pub(crate) fn snapshot(&self) -> Option<Arc<loom_ext::ExtensionSnapshot>> {
        self.inner
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *lock(&self.inner.waker) = waker;
    }

    #[cfg(any(feature = "scripting", test))]
    pub(crate) fn set_event_emitter(
        &self,
        emitter: Option<Arc<dyn Fn(loom_ext::ExtensionEvent) + Send + Sync>>,
    ) {
        *lock(&self.inner.emitter) = emitter;
    }

    pub(crate) fn emit(&self, event: loom_ext::ExtensionEvent) {
        let emitter = lock(&self.inner.emitter).clone();
        if let Some(emitter) = emitter {
            emitter(event);
        }
    }

    fn notify_waker(&self) {
        let waker = lock(&self.inner.waker).clone();
        if let Some(waker) = waker {
            waker();
        }
    }

    #[cfg(any(feature = "scripting", test))]
    pub(crate) fn wake(&self) {
        self.notify_waker();
    }

    pub(crate) fn set_shared_user_input_pending_flag(&self, flag: Arc<AtomicBool>) {
        *lock(&self.inner.shared_user_pending) = Some(flag.clone());
        self.set_user_pending_flag(self.local_user_pending() || flag.load(Ordering::SeqCst));
    }

    pub(crate) fn set_user_pending_flag(&self, _pending: bool) {
        // The user-input pending flag itself is owned by the caller; this
        // method exists for symmetry when a host needs to force a refresh.
    }

    pub(crate) fn local_user_pending(&self) -> bool {
        self.inner.local_user_pending.load(Ordering::SeqCst)
    }

    pub(crate) fn user_input_pending(&self) -> bool {
        if self.inner.local_user_pending.load(Ordering::SeqCst) {
            return true;
        }
        lock(&self.inner.shared_user_pending)
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    pub(crate) fn mark_local_user_pending(&self, pending: bool) {
        self.inner
            .local_user_pending
            .store(pending, Ordering::SeqCst);
    }

    pub(crate) fn clear_local_user_pending_if_drained(
        &self,
        pending: &Arc<Mutex<Vec<AgentInput>>>,
    ) {
        let empty = lock(pending).is_empty();
        if empty {
            self.inner.local_user_pending.store(false, Ordering::SeqCst);
        }
    }

    pub(crate) fn set_steer_target(&self, agent: Agent) {
        *lock(&self.inner.steer_target) = Some(SteerTarget { agent });
    }

    /// Install the agent that executes nested extension tool calls. Child
    /// runs use dedicated slots obtained from [`ExtensionRuntime::nested_sink_for_slot`].
    pub(crate) fn set_nested_agent(&self, agent: Agent) {
        *lock(&self.inner.nested_agent) = Some(agent);
    }

    pub(crate) fn nested_agent_slot(&self) -> NestedAgentSlot {
        Arc::clone(&self.inner.nested_agent)
    }

    #[cfg(feature = "scripting")]
    pub(crate) fn nested_sink_for_slot(
        &self,
        slot: NestedAgentSlot,
    ) -> Arc<dyn loom_ext::NestedToolExecutor> {
        Arc::new(NestedToolSink::new(self.clone(), slot))
    }

    /// Bounded history of nested tool calls executed by this runtime.
    pub(crate) fn nested_tool_records(&self) -> Vec<NestedToolCallRecord> {
        lock(&self.inner.nested_tracker).records()
    }

    pub(crate) fn set_model_context(&self, context: Option<ModelRuntimeContext>) {
        *self
            .inner
            .model_context
            .write()
            .unwrap_or_else(|e| e.into_inner()) = context;
    }

    pub(crate) fn set_background_source(
        &self,
        source: Option<Arc<dyn Fn() -> BackgroundWorkSummary + Send + Sync>>,
    ) {
        *self
            .inner
            .background_source
            .write()
            .unwrap_or_else(|e| e.into_inner()) = source;
    }

    pub(crate) fn external_background_summary(&self) -> BackgroundWorkSummary {
        let source = self
            .inner
            .background_source
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        source.map(|source| source()).unwrap_or_default()
    }

    pub(crate) fn set_root_scope(&self, scope: Option<ExecutionScope>) {
        *self
            .inner
            .root_scope
            .write()
            .unwrap_or_else(|e| e.into_inner()) = scope;
    }

    #[cfg(feature = "scripting")]
    pub(crate) fn root_scope(&self) -> Option<ExecutionScope> {
        self.inner
            .root_scope
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn set_plan_mode(&self, active: bool) {
        lock(&self.inner.state).plan_mode = active;
    }

    pub(crate) fn set_last_trigger(&self, trigger: impl Into<String>) {
        lock(&self.inner.state).last_trigger = trigger.into();
    }

    pub(crate) fn last_trigger(&self) -> String {
        lock(&self.inner.state).last_trigger.clone()
    }

    pub(crate) fn begin_turn(&self) {
        self.clear_ephemeral_ui_descriptors();
        let mut state = lock(&self.inner.state);
        state.turn_active = true;
        state.steerable = false;
    }

    pub(crate) fn set_steerable(&self, steerable: bool) {
        lock(&self.inner.state).steerable = steerable;
    }

    pub(crate) fn finish_turn(&self, interrupted: bool) {
        let _ = lock(&self.inner.active_cancel).take();
        let mut state = lock(&self.inner.state);
        state.turn_active = false;
        state.steerable = false;
        if interrupted {
            state.interrupted = true;
        }
        drop(state);
        if interrupted {
            // A user interrupt/cancel cancels every pending auxiliary model
            // job; resumed work must be re-submitted after the interrupt gate
            // clears.
            extension_jobs::cancel_all(self);
        }
        self.inner.local_user_pending.store(false, Ordering::SeqCst);
    }

    pub(crate) fn begin_turn_guard(&self, cancel: CancellationToken) -> TurnActiveGuard {
        self.begin_turn();
        self.set_active_cancel(Some(cancel.clone()));
        TurnActiveGuard::new(self.clone(), cancel)
    }

    pub(crate) fn note_user_prompt(&self) {
        let mut state = lock(&self.inner.state);
        state.interrupted = false;
        state.consecutive_extension_turns = 0;
        drop(state);
        self.inner.local_user_pending.store(false, Ordering::SeqCst);
    }

    /// Clear per-session admission, wake, and job state after switching to a
    /// fresh session identity.
    pub(crate) fn reset_for_session(&self) {
        extension_jobs::cancel_all(self);
        let mut state = lock(&self.inner.state);
        state.receipts.clear();
        state.consecutive_extension_turns = 0;
        state.interrupted = false;
        state.turn_active = false;
        state.steerable = false;
        state.wake_queue.clear();
        state.taken_wakes.clear();
        state.steered_messages.clear();
        drop(state);
        let _ = lock(&self.inner.active_cancel).take();
        self.clear_ui_descriptors();
        lock(&self.inner.pending_requests).clear();
        lock(&self.inner.state_updates).clear();
        self.inner.local_user_pending.store(false, Ordering::SeqCst);
        self.inner.shutdown.store(false, Ordering::SeqCst);
        let _ = extension_jobs::recover_abandoned(self);
    }

    pub(crate) fn set_shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.inner.shutdown.load(Ordering::SeqCst)
    }

    #[cfg(any(feature = "scripting", test))]
    pub(crate) fn push_state_update(&self, snapshot: ProtocolStateSnapshot) {
        lock(&self.inner.state_updates).push(StateUpdate { snapshot });
    }

    pub(crate) fn take_state_updates(&self) -> Vec<ProtocolStateSnapshot> {
        let drained: Vec<StateUpdate> = {
            let mut queue = lock(&self.inner.state_updates);
            queue.drain(..).collect()
        };
        drained.into_iter().map(|update| update.snapshot).collect()
    }

    pub(crate) fn allocate_request_id(&self) -> String {
        format!(
            "req-{}",
            self.inner.next_request_id.fetch_add(1, Ordering::SeqCst) + 1
        )
    }

    fn branch_matches(&self, leaf: &Option<String>) -> bool {
        let Some(leaf) = leaf else {
            return true;
        };
        let session_id = self.session_id();
        let Ok(session) = self.inner.store.load(&session_id) else {
            return false;
        };
        session
            .current_path()
            .map(|path| path.iter().any(|entry| entry.id == *leaf))
            .unwrap_or(false)
    }

    fn active_input_exists(&self, extension_id: &str, idempotency_key: &str) -> bool {
        let session_id = self.session_id();
        let Ok(session) = self.inner.store.load(&session_id) else {
            return false;
        };
        loom_session::find_extension_input(&session, extension_id, idempotency_key)
            .ok()
            .flatten()
            .is_some()
    }

    fn extension_loaded(&self, extension_id: &str) -> (bool, bool) {
        let snapshot = self.snapshot();
        let Some(snapshot) = snapshot else {
            return (false, false);
        };
        let Some(info) = snapshot
            .extensions()
            .into_iter()
            .find(|info| info.id.as_str() == extension_id || info.name == extension_id)
        else {
            return (false, false);
        };
        let enabled = self.config_extension_enabled_for(info.id.as_str(), &info.name);
        (true, enabled)
    }

    fn config_extension_enabled_for(&self, id: &str, name: &str) -> bool {
        let configs = self.inner.configs.read().unwrap_or_else(|e| e.into_inner());
        for key in [name, id] {
            if let Some(object) = configs.get(key).and_then(Value::as_object)
                && let Some(enabled) = object.get("enabled").and_then(Value::as_bool)
            {
                return enabled;
            }
        }
        true
    }

    fn generation_current(&self, generation: Generation) -> bool {
        match self.snapshot() {
            Some(snapshot) => snapshot.generation() == generation,
            None => true,
        }
    }

    fn record_receipt(&self, key: (String, String), receipt: Receipt) {
        lock(&self.inner.state).receipts.insert(key, receipt);
    }

    fn latest_leaf(&self) -> Option<String> {
        let session_id = self.session_id();
        let session = self.inner.store.load(&session_id).ok()?;
        session
            .current_path()
            .ok()?
            .last()
            .map(|entry| entry.id.clone())
    }

    fn admit(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> AdmissionResult {
        if self.is_shutdown() {
            return AdmissionResult::refused(InputRefusal::Cancelled);
        }
        if !self.generation_current(generation) {
            return AdmissionResult::refused(InputRefusal::Cancelled);
        }
        let (loaded, enabled) = self.extension_loaded(extension_id);
        if !loaded || !enabled {
            return AdmissionResult::refused(InputRefusal::Disabled);
        }
        if request.idempotency_key.trim().is_empty() || input_is_empty(&request.input) {
            return AdmissionResult::refused(InputRefusal::InvalidInput);
        }
        let receipt_key = (
            extension_id.to_string(),
            request.idempotency_key.trim().to_string(),
        );
        let idempotency_key = request.idempotency_key.trim().to_string();
        let existing_receipt = lock(&self.inner.state).receipts.get(&receipt_key).cloned();
        if let Some(prior) = existing_receipt
            && self.receipt_on_active_branch(&prior)
        {
            return duplicate_from_receipt(&prior);
        }
        if self.active_input_exists(extension_id, &idempotency_key) {
            let outcome = match request.delivery {
                InputDelivery::Queue => InputOutcome::Queued,
                _ => InputOutcome::Started,
            };
            let receipt = Receipt {
                outcome,
                reason: Some(InputRefusal::Duplicate),
                branch_leaf: self.latest_leaf(),
            };
            self.record_receipt(receipt_key, receipt);
            return AdmissionResult {
                outcome,
                reason: Some(InputRefusal::Duplicate),
                wake: false,
            };
        }

        let (plan_mode, interrupted) = {
            let state = lock(&self.inner.state);
            (state.plan_mode, state.interrupted)
        };
        if plan_mode {
            return self.refuse(
                receipt_key,
                extension_id,
                InputRefusal::Host {
                    code: "plan_mode".to_string(),
                    message: "plan mode blocks extension input".to_string(),
                },
            );
        }
        if interrupted {
            return self.refuse(receipt_key, extension_id, InputRefusal::Interrupted);
        }
        match request.delivery {
            InputDelivery::StartIfIdle => {
                let summary = self.external_background_summary();
                if summary.active > 0 || summary.queued > 0 {
                    return self.refuse(receipt_key, extension_id, InputRefusal::BackgroundWork);
                }
                if self.user_input_pending() {
                    return self.refuse(receipt_key, extension_id, InputRefusal::PendingUserInput);
                }
                let (at_limit, queue_full, turn_active) = {
                    let state = lock(&self.inner.state);
                    (
                        state.consecutive_extension_turns
                            >= self.inner.settings.max_consecutive_turns(),
                        state.wake_queue.len() >= self.inner.settings.max_pending_inputs(),
                        state.turn_active,
                    )
                };
                if at_limit {
                    return self.refuse(receipt_key, extension_id, InputRefusal::ConfigLimit);
                }
                if queue_full {
                    return self.refuse(receipt_key, extension_id, InputRefusal::AdmissionLimit);
                }
                if turn_active {
                    return self.refuse(receipt_key, extension_id, InputRefusal::Busy);
                }
                let Some((entry_id, message, expected)) =
                    self.persist_input(extension_id, &request, &idempotency_key)
                else {
                    return AdmissionResult::refused(InputRefusal::Cancelled);
                };
                let wake_input = match request.visibility {
                    InputVisibility::User => request.input.clone(),
                    InputVisibility::ModelOnly => AgentInput::default(),
                };
                {
                    let mut state = lock(&self.inner.state);
                    state.wake_queue.push_back(ExtensionWakeEntry {
                        input: wake_input,
                        trigger: format!("extension:{extension_id}"),
                        queue_only: false,
                    });
                    state.consecutive_extension_turns =
                        state.consecutive_extension_turns.saturating_add(1);
                    state.receipts.insert(
                        receipt_key,
                        Receipt {
                            outcome: InputOutcome::Started,
                            reason: None,
                            branch_leaf: Some(entry_id),
                        },
                    );
                }
                let _ = (message, expected);
                AdmissionResult {
                    outcome: InputOutcome::Started,
                    reason: None,
                    wake: true,
                }
            }
            InputDelivery::Queue => {
                if self.user_input_pending() {
                    return self.refuse(receipt_key, extension_id, InputRefusal::PendingUserInput);
                }
                let queue_full = lock(&self.inner.state).wake_queue.len()
                    >= self.inner.settings.max_pending_inputs();
                if queue_full {
                    return self.refuse(receipt_key, extension_id, InputRefusal::AdmissionLimit);
                }
                let Some((entry_id, _message, _expected)) =
                    self.persist_input(extension_id, &request, &idempotency_key)
                else {
                    return AdmissionResult::refused(InputRefusal::Cancelled);
                };
                let wake_input = match request.visibility {
                    InputVisibility::User => request.input.clone(),
                    InputVisibility::ModelOnly => AgentInput::default(),
                };
                {
                    let mut state = lock(&self.inner.state);
                    state.wake_queue.push_back(ExtensionWakeEntry {
                        input: wake_input,
                        trigger: format!("extension:{extension_id}"),
                        queue_only: true,
                    });
                    state.receipts.insert(
                        receipt_key,
                        Receipt {
                            outcome: InputOutcome::Queued,
                            reason: None,
                            branch_leaf: Some(entry_id),
                        },
                    );
                }
                AdmissionResult {
                    outcome: InputOutcome::Queued,
                    reason: None,
                    wake: true,
                }
            }
            InputDelivery::Steer => {
                let (turn_active, steerable) = {
                    let state = lock(&self.inner.state);
                    (state.turn_active, state.steerable)
                };
                if !turn_active {
                    return self.refuse(receipt_key, extension_id, InputRefusal::NoActiveTurn);
                }
                if !steerable {
                    return self.refuse(receipt_key, extension_id, InputRefusal::TurnNotSteerable);
                }
                let target = lock(&self.inner.steer_target)
                    .as_ref()
                    .map(|target| target.agent.clone());
                let Some(target) = target else {
                    return self.refuse(receipt_key, extension_id, InputRefusal::TurnNotSteerable);
                };
                let Some((entry_id, _message, expected)) =
                    self.persist_input(extension_id, &request, &idempotency_key)
                else {
                    return AdmissionResult::refused(InputRefusal::Cancelled);
                };
                target.steer(request.input.clone());
                {
                    let mut state = lock(&self.inner.state);
                    state.steered_messages.push_back(expected);
                    state.receipts.insert(
                        receipt_key,
                        Receipt {
                            outcome: InputOutcome::Started,
                            reason: None,
                            branch_leaf: Some(entry_id),
                        },
                    );
                }
                AdmissionResult {
                    outcome: InputOutcome::Started,
                    reason: None,
                    wake: false,
                }
            }
        }
    }

    fn receipt_on_active_branch(&self, receipt: &Receipt) -> bool {
        self.branch_matches(&receipt.branch_leaf)
    }

    fn refuse(
        &self,
        key: (String, String),
        _extension_id: &str,
        refusal: InputRefusal,
    ) -> AdmissionResult {
        let branch_leaf = self.latest_leaf();
        self.record_receipt(
            key,
            Receipt {
                outcome: InputOutcome::Refused,
                reason: Some(refusal.clone()),
                branch_leaf,
            },
        );
        AdmissionResult::refused(refusal)
    }

    fn persist_input(
        &self,
        extension_id: &str,
        request: &RuntimeInputRequest,
        idempotency_key: &str,
    ) -> Option<(String, Message, Message)> {
        let source = format!("extension:{extension_id}");
        let message = request
            .input
            .to_user_message()
            .with_provenance(MessageProvenance {
                source,
                trust: ContextTrust::Untrusted,
                kind: "extension_input".to_string(),
            });
        let session_id = self.session_id();
        let entry = self
            .inner
            .store
            .append(
                &session_id,
                EntryKind::ExtensionInput {
                    extension: extension_id.to_string(),
                    source: format!("extension:{extension_id}"),
                    trigger: request.trigger.clone(),
                    visibility: to_session_visibility(request.visibility),
                    idempotency_key: idempotency_key.to_string(),
                    message: message.clone(),
                },
            )
            .ok()?;
        Some((entry.id, message, request.input.to_user_message()))
    }

    pub(crate) fn admit_request(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> AdmissionResult {
        let result = self.admit(extension_id, generation, request);
        if result.wake {
            self.notify_waker();
        }
        result
    }

    pub(crate) fn flush_inner(&self) {
        let pending: Vec<PendingRequest> = {
            let mut queue = lock(&self.inner.pending_requests);
            queue.drain(..).collect()
        };
        for pending in pending {
            let result = self.admit(&pending.extension_id, pending.generation, pending.request);
            self.emit(loom_ext::ExtensionEvent::ExtensionInputResult {
                request_id: pending.request_id,
                outcome: result.outcome,
                reason: result.reason,
            });
            if result.wake {
                self.notify_waker();
            }
        }
    }

    pub(crate) fn take_wake_inputs(&self) -> Vec<WakeInput> {
        let entries: Vec<ExtensionWakeEntry> = {
            let mut state = lock(&self.inner.state);
            let entries: Vec<_> = state.wake_queue.drain(..).collect();
            for entry in &entries {
                state.taken_wakes.push_back(TakenWake {
                    input: entry.input.clone(),
                    trigger: entry.trigger.clone(),
                });
            }
            entries
        };
        entries
            .into_iter()
            .map(|entry| {
                let wake = WakeInput::entry_backed(entry.input);
                if entry.queue_only {
                    wake.queue_only()
                } else {
                    wake
                }
            })
            .collect()
    }

    pub(crate) fn queued_wake_count(&self) -> usize {
        lock(&self.inner.state).wake_queue.len()
    }

    /// Match a wake turn input against the extension wake entries taken from
    /// the queue and return the trigger stamped when it was admitted.
    pub(crate) fn match_wake_trigger(&self, input: &AgentInput) -> Option<String> {
        let mut state = lock(&self.inner.state);
        let position = state
            .taken_wakes
            .iter()
            .position(|wake| &wake.input == input)?;
        state.taken_wakes.remove(position).map(|wake| wake.trigger)
    }

    /// Consume a user message produced by a steered extension input so the
    /// turn loop does not append a duplicate `Message` entry.
    pub(crate) fn consume_steered_message(&self, message: &Message) -> bool {
        if message.role != Role::User {
            return false;
        }
        let mut state = lock(&self.inner.state);
        if let Some(position) = state
            .steered_messages
            .iter()
            .position(|expected| expected.content == message.content)
        {
            state.steered_messages.remove(position);
            return true;
        }
        if let Some(position) = state.taken_wakes.iter().position(|wake| {
            wake.input.to_user_message().content == message.content && !wake.input.is_empty()
        }) {
            state.taken_wakes.remove(position);
            return true;
        }
        false
    }

    pub(crate) fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError> {
        extension_jobs::submit(self, extension_id, generation, request)
    }

    pub(crate) fn cancel_job(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<bool, LoomError> {
        extension_jobs::cancel(self, extension_id, generation, job_id)
    }

    pub(crate) fn cancel_all_jobs(&self) {
        extension_jobs::cancel_all(self);
    }

    pub(crate) fn job_status(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<Option<JobInfo>, LoomError> {
        extension_jobs::status(self, extension_id, generation, job_id)
    }

    pub(crate) fn list_jobs(
        &self,
        extension_id: &str,
        generation: Generation,
    ) -> Result<Vec<JobInfo>, LoomError> {
        extension_jobs::list(self, extension_id, generation)
    }

    pub(crate) fn recover_abandoned_jobs(&self) -> Result<(), LoomError> {
        extension_jobs::recover_abandoned(self)
    }

    pub(crate) fn active_job_count(&self) -> usize {
        lock(&self.inner.jobs).len()
    }

    pub(crate) fn verify_generation_for_job(
        &self,
        generation: Generation,
    ) -> Result<(), LoomError> {
        if let Some(snapshot) = self.snapshot()
            && snapshot.generation() != generation
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "stale extension generation: handle is at generation {generation}, active generation is {}",
                    snapshot.generation()
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn validate_loaded_for_job(
        &self,
        extension_id: &str,
        generation: Generation,
    ) -> Result<(), LoomError> {
        self.verify_generation_for_job(generation)?;
        let (loaded, enabled) = self.extension_loaded(extension_id);
        if !loaded || !enabled {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("extension `{extension_id}` is not loaded or is disabled"),
            ));
        }
        Ok(())
    }

    fn model_context(&self) -> Option<ModelRuntimeContext> {
        self.inner
            .model_context
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn store_handle(&self) -> Arc<dyn SessionStore> {
        self.inner.store.clone()
    }
}

fn duplicate_from_receipt(receipt: &Receipt) -> AdmissionResult {
    let reason = match receipt.outcome {
        InputOutcome::Refused => receipt.reason.clone(),
        InputOutcome::Started | InputOutcome::Queued => Some(InputRefusal::Duplicate),
    };
    AdmissionResult {
        outcome: receipt.outcome,
        reason,
        wake: false,
    }
}
