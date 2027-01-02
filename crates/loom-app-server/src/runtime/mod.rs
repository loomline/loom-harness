mod handles;
mod input_queue;
mod snapshot;
mod state;
mod ui_prompts;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use loom_core::{CancellationToken, LoomError};
use loom_protocol::methods;
use loom_protocol::subsession::SubsessionDescriptor;
use loom_protocol::{
    Notification, SessionEvent, SessionEventParams, SessionInfo, SessionUsageSummary,
};
use loom_session::SessionStore;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use uuid::Uuid;

use crate::backend::{ModelSwitchHandle, SessionBackend};
use crate::extension_ui::ExtensionUiShared;
use crate::journal::JournalFile;
use crate::ownership::{
    IdempotencyCache, SessionOwnershipRegistry, SubsessionIdempotency, event_correlation,
};
use crate::server::Outbound;

pub use input_queue::{TrackedQueuedInput, build_queued_input_item};
pub use snapshot::resolve_stale_pending;
pub(crate) use snapshot::{
    TRANSCRIPT_PAGE_BYTE_BUDGET, drain_extension_and_ui_updates,
    emit_diagnostics_if_changed_locked, emit_extension_content_updates_locked,
    emit_extension_state_updates_locked, emit_themes_if_changed_locked,
    emit_ui_descriptor_updates_locked, emit_ui_resources_locked, extension_state_snapshots,
    has_abandoned_invocation, is_resumable_state, normalize_ui_state, preview_and_bound_messages,
    transcript_byte_budget,
};
pub use state::{
    ActiveTurnState, PauseRequest, PendingUserMessage, QueuedTurn, RuntimeState, TurnPauseGuard,
    reconcile_pending_user_messages,
};
pub(crate) use state::{
    BoundedIdSet, ExclusiveOpGuard, ExclusiveOpKind, apply_context_info, latest_session_model,
    latest_session_model_identity, latest_session_name, latest_user_message_preview,
    merge_runtime_info_identity, messages_match, projected_store_state,
};
use state::{event_context, trim_journal};

/// Process-global epoch source; lazily seeded from wall-clock nanoseconds
/// (clamped to a non-zero 52-bit safe integer) so restarting a server without
/// a durable journal never collides on `log_epoch = 1`.
static NEXT_LOG_EPOCH: AtomicU64 = AtomicU64::new(0);

fn next_log_epoch() -> u64 {
    loop {
        let current = NEXT_LOG_EPOCH.load(Ordering::SeqCst);
        if current == 0 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos() as u64;
            let seed = (nanos % (1u64 << 52)).max(1);
            if NEXT_LOG_EPOCH
                .compare_exchange(0, seed, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return seed;
            }
            continue;
        }
        return NEXT_LOG_EPOCH
            .fetch_add(1, Ordering::SeqCst)
            .saturating_add(1);
    }
}

pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// State shared between the runtime handle and the permission broker (the
/// broker must not hold the runtime itself, which owns the backend that owns
/// the broker).
pub struct RuntimeShared {
    pub session_id: String,
    /// Epoch of this runtime's event log; stamped on every emitted event.
    pub log_epoch: u64,
    pub store: Arc<dyn SessionStore>,
    /// Server-level ownership & subscriber fan-out registry.
    pub ownership: Arc<SessionOwnershipRegistry>,
    /// Cancelled when the owning connection shuts down (only used for
    /// standalone single-connection runtimes).
    outbound_close: CancellationToken,
    pub interaction_timeout: Option<Duration>,
    pub state: AsyncMutex<RuntimeState>,
    /// Serializes all interaction resolution paths (client resolve, cancel,
    /// turn cleanup) so a persisted pending interaction is resolved once and
    /// events stay ordered. Lock order is `interaction_lock` then `state`.
    pub interaction_lock: AsyncMutex<()>,
    max_journal_events: usize,
    /// Durable journal when `ServerConfig::journal_dir` is configured.
    journal: Option<JournalFile>,
    /// Set when `session/delete` removes the runtime; suppresses any further
    /// events or journal writes from a still-running turn task.
    deleted: AtomicBool,
    /// Set while `session/delete` is shutting down the runtime and deleting
    /// storage; new prompts/turns and reloads must not attach to it.
    deleting: AtomicBool,
    /// Set when `session/unsubscribe` detaches the runtime from its
    /// connection; suppresses later emits from any in-flight work so the
    /// connection stops receiving events for the old runtime.
    unsubscribed: AtomicBool,
    /// Per-child seq counters for forwarded child/subagent events. Kept
    /// separate from the parent session's `RuntimeState::seq` so child events
    /// never perturb the parent's journal or replay cursors, and shared per
    /// connection so `session/history` can report a child's forwarded-event
    /// cursor consistently across runtimes.
    child_event_seqs: Arc<std::sync::Mutex<HashMap<String, u64>>>,
    /// True while queued user input (follow-ups or not-yet-installed steers)
    /// is waiting. Shared with the backend for extension input admission.
    pub user_input_pending: Arc<AtomicBool>,
    /// True when the backend reported permanent `Killed` state.
    killed: AtomicBool,
    /// True when the backend represents a narrowed child session whose
    /// `approved_always` resolutions must never persist to a global recorder.
    narrowed_child: AtomicBool,
    /// Optional parent session id stamped onto bubbled pending interactions.
    parent_session_id: std::sync::RwLock<Option<String>>,
    /// Optional source label stamped onto bubbled pending interactions.
    source_label: std::sync::RwLock<Option<String>>,
    /// Cached pause reason when the session is paused without holding the backend lock.
    pause_reason: std::sync::RwLock<Option<String>>,
    /// Cached own subsession descriptor refreshed whenever the backend lock is held.
    subsession: std::sync::RwLock<Option<SubsessionDescriptor>>,
    /// Cached child subsession descriptors refreshed whenever the backend lock is held.
    child_subsessions: std::sync::RwLock<Vec<SubsessionDescriptor>>,
    /// Optional lock-free model switch handle exposed by the backend.
    model_switch_handle: std::sync::RwLock<Option<Arc<dyn ModelSwitchHandle>>>,
    /// Serializes concurrent `session/set_model` handle calls with
    /// `SessionInfo` / `StateChanged` publication.
    pub(crate) model_switch_lock: tokio::sync::Mutex<()>,
    /// Optional lock-free mid-turn permission mode switch handle exposed by the backend.
    permission_mode_switch_handle:
        std::sync::RwLock<Option<Arc<dyn crate::permission_control::PermissionModeSwitchHandle>>>,
    /// Serializes concurrent `session/set_permission_mode` handle calls with
    /// `SessionInfo` / `StateChanged` publication.
    pub(crate) permission_mode_switch_lock: tokio::sync::Mutex<()>,
    /// Optional lock-free command completion handle exposed by the backend.
    command_completer: std::sync::RwLock<Option<Arc<dyn crate::backend::CommandCompleter>>>,
    /// Optional lock-free parent-hosted subsession control handle.
    subsession_control: std::sync::RwLock<Option<Arc<dyn crate::backend::SubsessionControl>>>,
    /// Optional lock-free detached task inspection and control handle.
    task_control: std::sync::RwLock<Option<Arc<dyn crate::TaskControl>>>,
    /// Lock-free copy of the durable sequence counter for transient events.
    last_seq: AtomicU64,
    /// Lock-free cached `(background_tasks, subagents)` counts for live
    /// `active_work_updated` emissions.
    cached_background_tasks: std::sync::atomic::AtomicUsize,
    cached_subagents: std::sync::atomic::AtomicUsize,
    /// Per-task emission counter so `task/stop` skips duplicate `TaskUpdated`
    /// emissions when a `TaskEventSink` already reported the state change.
    task_event_revisions: std::sync::Mutex<HashMap<String, u64>>,
    /// Optional lock-free handle draining client-visible extension content
    /// updates while a turn holds the backend lock.
    pub(crate) extension_content_drainer:
        std::sync::RwLock<Option<crate::backend::ExtensionContentDrainer>>,
    pub(crate) context_event_drainer:
        std::sync::RwLock<Option<crate::backend::ContextEventDrainer>>,
    /// Separate bounded idempotency cache and in-flight coalescer for
    /// parent-routed subsession prompts.
    pub(crate) subsession_idempotency: SubsessionIdempotency,
    /// Count of in-flight prompts routing from this standalone child wrapper
    /// to its owning parent `SubsessionControl`, keeping routing atomic with
    /// standalone turn activation.
    pub(crate) routing_to_subsession: tokio::sync::watch::Sender<usize>,
    /// Authoritative set of active UI prompt IDs (interactions + extension UI).
    pending_ui_prompt_ids: std::sync::Mutex<BTreeSet<String>>,
}

/// Whether a [`SessionRuntime`] owns its `RuntimeShared` lifecycle or wraps a
/// parent-hosted child broker handle.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeOwnership {
    #[default]
    Standalone,
    /// Shares `ownership.child_shared` with a live parent session; teardown
    /// only detaches and shuts down this wrapper's own UI, tasks, and backend.
    ParentHostedChild,
}

pub struct SessionRuntime {
    pub(crate) shared: Arc<RuntimeShared>,
    pub(crate) backend: AsyncMutex<Box<dyn SessionBackend>>,
    pub(crate) extension_ui: Option<Arc<ExtensionUiShared>>,
    pub(crate) extensions_enabled: bool,
    pub(crate) ownership: RuntimeOwnership,
    /// Set when `session/unsubscribe` removes this wrapper runtime (including
    /// when `shared` is a parent-hosted child `RuntimeShared` that stays live).
    pub(crate) detached: AtomicBool,
    /// Connection-scoped listener tasks owned by this runtime. Shutdown aborts
    /// them explicitly so no background task outlives the connection.
    pub(crate) background_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl SessionRuntime {
    /// Marks this wrapper runtime as detached by `session/unsubscribe`.
    pub fn mark_detached(&self) {
        self.detached.store(true, Ordering::SeqCst);
    }

    /// True once this wrapper runtime has been detached and is shutting down.
    pub fn is_detached(&self) -> bool {
        self.detached.load(Ordering::SeqCst)
    }

    /// True when this runtime wraps a parent-hosted child `RuntimeShared`,
    /// checked against both the construction tag and the live `child_shared`
    /// registry via `Arc::ptr_eq`.
    pub(crate) fn shares_parent_hosted_child(&self) -> bool {
        self.ownership == RuntimeOwnership::ParentHostedChild
            || self
                .shared
                .ownership
                .is_parent_hosted_child_shared(&self.shared)
    }

    /// Marks this wrapper detached; only marks `shared` unsubscribed for
    /// standalone runtimes so parent-hosted children stay live.
    pub(crate) fn mark_detached_for_teardown(&self) -> bool {
        let is_child = self.shares_parent_hosted_child();
        self.mark_detached();
        if !is_child {
            self.shared.mark_unsubscribed();
        }
        is_child
    }

    /// Drains and aborts wrapper-owned background listener tasks.
    pub(crate) fn take_background_tasks(&self) -> Vec<tokio::task::JoinHandle<()>> {
        self.background_tasks
            .lock()
            .map(|mut tasks| std::mem::take(&mut *tasks))
            .unwrap_or_default()
    }
}

impl Drop for SessionRuntime {
    fn drop(&mut self) {
        if let Some(extension_ui) = &self.extension_ui {
            extension_ui.clear_session_resources(&self.shared.session_id);
        }
        if let Ok(tasks) = self.background_tasks.get_mut() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
    }
}

struct AssembleRuntimeArgs {
    session_id: String,
    store: Arc<dyn SessionStore>,
    ownership: Arc<SessionOwnershipRegistry>,
    outbound_close: CancellationToken,
    max_journal_events: usize,
    model: Option<String>,
    usage: Option<SessionUsageSummary>,
    log_epoch: u64,
    seq: u64,
    journal: VecDeque<SessionEventParams>,
    journal_file: Option<JournalFile>,
}

impl RuntimeShared {
    pub fn new(
        session_id: String,
        store: Arc<dyn SessionStore>,
        outbound: mpsc::Sender<Outbound>,
        max_journal_events: usize,
    ) -> Self {
        let outbound_close = CancellationToken::new();
        let ownership = Arc::new(SessionOwnershipRegistry::new());
        ownership.add_subscriber(&session_id, outbound, outbound_close.clone());
        Self::assemble(AssembleRuntimeArgs {
            session_id,
            store,
            ownership,
            outbound_close,
            max_journal_events: max_journal_events.max(1),
            model: None,
            usage: None,
            log_epoch: next_log_epoch(),
            seq: 0,
            journal: VecDeque::new(),
            journal_file: None,
        })
    }

    /// Constructs shared runtime state, restoring epoch, seq, and journal tail
    /// from `journal_dir` when configured.
    pub fn with_journal(
        session_id: String,
        store: Arc<dyn SessionStore>,
        outbound: mpsc::Sender<Outbound>,
        max_journal_events: usize,
        model: Option<String>,
        journal_dir: Option<&Path>,
    ) -> Result<Self, LoomError> {
        let outbound_close = CancellationToken::new();
        let ownership = Arc::new(SessionOwnershipRegistry::new());
        ownership.add_subscriber(&session_id, outbound, outbound_close.clone());
        Self::with_ownership_and_journal(
            session_id,
            store,
            ownership,
            max_journal_events,
            model,
            journal_dir,
            None,
        )
    }

    /// Constructs shared runtime state backed by a server-level
    /// [`SessionOwnershipRegistry`] for multi-client event fan-out.
    // Called directly by `loom-coding-agent`; keep public signature stable.
    #[allow(clippy::too_many_arguments)]
    pub fn with_ownership_and_journal(
        session_id: String,
        store: Arc<dyn SessionStore>,
        ownership: Arc<SessionOwnershipRegistry>,
        max_journal_events: usize,
        model: Option<String>,
        journal_dir: Option<&Path>,
        usage: Option<SessionUsageSummary>,
    ) -> Result<Self, LoomError> {
        let max_journal_events = max_journal_events.max(1);
        let (journal, log_epoch, seq, entries) = match journal_dir {
            Some(dir) => {
                let (file, restore) = JournalFile::open(dir, &session_id, max_journal_events)?;
                (Some(file), restore.log_epoch, restore.seq, restore.journal)
            }
            None => (None, next_log_epoch(), 0, VecDeque::new()),
        };
        Ok(Self::assemble(AssembleRuntimeArgs {
            session_id,
            store,
            ownership,
            outbound_close: CancellationToken::new(),
            max_journal_events,
            model,
            usage,
            log_epoch,
            seq,
            journal: entries,
            journal_file: journal,
        }))
    }

    fn assemble(args: AssembleRuntimeArgs) -> Self {
        let AssembleRuntimeArgs {
            session_id,
            store,
            ownership,
            outbound_close,
            max_journal_events,
            model,
            usage,
            log_epoch,
            seq,
            journal,
            journal_file,
        } = args;
        Self {
            session_id,
            log_epoch,
            store,
            ownership,
            outbound_close,
            interaction_timeout: None,
            state: AsyncMutex::new(RuntimeState {
                log_epoch,
                seq,
                journal,
                model,
                provider: None,
                usage,
                exclusive_op: None,
                follow_ups: VecDeque::new(),
                queued_inputs: VecDeque::new(),
                next_queued_input_seq: 1,
                pending_user_messages: Vec::new(),
                seen_extension_content_ids: BoundedIdSet::default(),
                waiters: HashMap::new(),
                input_waiters: HashMap::new(),
                interaction_deadlines: HashMap::new(),
                idempotency: IdempotencyCache::default(),
                active_work: (0, 0),
                commands: None,
                resource_diagnostics: None,
                extensions: None,
                models: None,
                info: SessionInfo::default(),
                remembered_approvals: Vec::new(),
                approval_recorder: None,
                context_window: None,
                ui_descriptors: Vec::new(),
                ui_render_descriptors: Vec::new(),
                ui_resources: Vec::new(),
                themes: Vec::new(),
                diagnostics: Vec::new(),
            }),
            interaction_lock: AsyncMutex::new(()),
            max_journal_events,
            journal: journal_file,
            deleted: AtomicBool::new(false),
            deleting: AtomicBool::new(false),
            unsubscribed: AtomicBool::new(false),
            child_event_seqs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            user_input_pending: Arc::new(AtomicBool::new(false)),
            killed: AtomicBool::new(false),
            narrowed_child: AtomicBool::new(false),
            parent_session_id: std::sync::RwLock::new(None),
            source_label: std::sync::RwLock::new(None),
            pause_reason: std::sync::RwLock::new(None),
            subsession: std::sync::RwLock::new(None),
            child_subsessions: std::sync::RwLock::new(Vec::new()),
            model_switch_handle: std::sync::RwLock::new(None),
            model_switch_lock: tokio::sync::Mutex::new(()),
            permission_mode_switch_handle: std::sync::RwLock::new(None),
            permission_mode_switch_lock: tokio::sync::Mutex::new(()),
            command_completer: std::sync::RwLock::new(None),
            subsession_control: std::sync::RwLock::new(None),
            task_control: std::sync::RwLock::new(None),
            last_seq: AtomicU64::new(seq),
            cached_background_tasks: std::sync::atomic::AtomicUsize::new(0),
            cached_subagents: std::sync::atomic::AtomicUsize::new(0),
            task_event_revisions: std::sync::Mutex::new(HashMap::new()),
            extension_content_drainer: std::sync::RwLock::new(None),
            context_event_drainer: std::sync::RwLock::new(None),
            subsession_idempotency: SubsessionIdempotency::default(),
            routing_to_subsession: tokio::sync::watch::channel(0).0,
            pending_ui_prompt_ids: std::sync::Mutex::new(BTreeSet::new()),
        }
    }

    /// Configures an optional timeout applied to newly created pending
    /// interactions on this runtime.
    pub(crate) fn with_interaction_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.interaction_timeout = timeout;
        self
    }

    /// Updates the shared pending-user-input flag from the current runtime
    /// state. Callers hold the state lock after mutating `follow_ups`,
    /// `pending_steers`, or `active`.
    pub fn sync_user_input_pending(&self, state: &RuntimeState) {
        let pending = !state.follow_ups.is_empty()
            || state
                .active_turn()
                .is_some_and(|active| !active.pending_steers.is_empty());
        self.user_input_pending.store(pending, Ordering::SeqCst);
    }

    /// Assigns the next durable `seq`, records the event in the bounded journal
    /// (and durable journal file when configured), and enqueues the
    /// `session/event` notification while holding the state lock. Holding the
    /// lock across the awaited enqueue keeps seq order, journal order, and
    /// outbound order identical and applies backpressure without dropping
    /// events.
    ///
    /// Transient events (such as `tool_update`) stream live with the current
    /// durable `seq` but never advance it, are never stored in the journal or
    /// durable file, and never count toward replay coverage.
    pub async fn emit(&self, event: SessionEvent) {
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        let mut state = self.state.lock().await;
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        self.emit_locked(&mut state, event).await;
    }

    /// Emits an event while the caller already holds the runtime state lock.
    /// Used when an event pair must be ordered atomically with turn setup or
    /// steering against snapshot/delete decisions.
    pub async fn emit_locked(&self, state: &mut RuntimeState, event: SessionEvent) {
        self.emit_with_routing_locked(state, event, true).await;
    }

    /// Emits an event on this runtime's own log epoch and sequence stream
    /// (recording it in the journal unless transient) and delivers it only to
    /// subscribers of `self.session_id`, without bubbling to a parent session.
    pub async fn emit_local(&self, event: SessionEvent) {
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        let mut state = self.state.lock().await;
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        self.emit_with_routing_locked(&mut state, event, false)
            .await;
    }

    async fn emit_with_routing_locked(
        &self,
        state: &mut RuntimeState,
        event: SessionEvent,
        bubble_to_parent: bool,
    ) {
        let prompt_transition = match &event {
            SessionEvent::InteractionPending { interaction } => {
                Some((true, format!("interaction:{}", interaction.id)))
            }
            SessionEvent::InteractionResolved { interaction_id, .. } => {
                Some((false, format!("interaction:{interaction_id}")))
            }
            _ => None,
        };
        self.emit_raw_locked(state, event, bubble_to_parent).await;
        if let Some((opened, key)) = prompt_transition {
            if opened {
                self.register_ui_prompt_locked(state, key).await;
            } else {
                self.unregister_ui_prompt_locked(state, &key).await;
            }
        }
    }

    /// Emit a session event stamped with authoritative `(execution, frame)`
    /// lineage from the core loop rather than post-hoc correlation guessing.
    pub async fn emit_with_envelope(
        &self,
        event: SessionEvent,
        execution: loom_core::ExecutionRef,
        frame: loom_core::ExecutionFrame,
    ) {
        let mut state = self.state.lock().await;
        self.emit_raw_locked_with_corr(&mut state, event, true, Some((execution, frame)))
            .await;
    }

    async fn emit_raw_locked(
        &self,
        state: &mut RuntimeState,
        event: SessionEvent,
        bubble_to_parent: bool,
    ) {
        self.emit_raw_locked_with_corr(state, event, bubble_to_parent, None)
            .await;
    }

    async fn emit_raw_locked_with_corr(
        &self,
        state: &mut RuntimeState,
        event: SessionEvent,
        bubble_to_parent: bool,
        authoritative_corr: Option<(loom_core::ExecutionRef, loom_core::ExecutionFrame)>,
    ) {
        if self.is_deleted() || self.is_unsubscribed() || self.outbound_close.is_cancelled() {
            return;
        }
        if let Some(context) = event_context(&event) {
            state.info.context = Some(context.clone());
        }
        let transient = event.is_transient();
        if !transient {
            state.seq += 1;
            self.last_seq.store(state.seq, Ordering::SeqCst);
        }
        let seq = state.seq;
        let (execution, frame) = match authoritative_corr {
            Some(pair) => pair,
            None => {
                let active_turn_id = state.active_turn().map(|active| active.turn_id.as_str());
                event_correlation(&self.session_id, active_turn_id, &event)
            }
        };
        let params = SessionEventParams {
            session_id: self.session_id.clone(),
            log_epoch: state.log_epoch,
            seq,
            event_id: Uuid::new_v4().simple().to_string(),
            timestamp: now_unix_ms(),
            execution: Some(execution),
            frame: Some(frame),
            event,
        };
        if !transient {
            state.journal.push_back(params.clone());
            trim_journal(state, self.max_journal_events);
            if let Some(journal) = &self.journal {
                // A journal write failure must not break the live event stream
                // the client still receives the event and can fall back to a snapshot.
                let _ = journal.record_async(params.clone()).await;
            }
        }
        if transient {
            let value = serde_json::to_value(&params).expect("session event params serialize");
            let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
            self.ownership
                .broadcast_transient(&self.session_id, notification);
        } else if matches!(
            params.event,
            SessionEvent::UiDescriptors { .. } | SessionEvent::UiResources { .. }
        ) {
            self.ownership
                .broadcast_per_subscriber(&self.session_id, |caps| {
                    let filtered_event = match &params.event {
                        SessionEvent::UiDescriptors {
                            descriptors,
                            render_descriptors,
                        } => {
                            let (descriptors, render_descriptors) =
                                crate::extension_ui::filter_descriptors_for_client(
                                    caps,
                                    descriptors.clone(),
                                    render_descriptors.clone(),
                                );
                            SessionEvent::UiDescriptors {
                                descriptors,
                                render_descriptors,
                            }
                        }
                        SessionEvent::UiResources { ui_resources } => SessionEvent::UiResources {
                            ui_resources: crate::extension_ui::filter_resources_for_client(
                                caps,
                                ui_resources.clone(),
                            ),
                        },
                        other => other.clone(),
                    };
                    let mut per_client = params.clone();
                    per_client.event = filtered_event;
                    let value =
                        serde_json::to_value(&per_client).expect("session event params serialize");
                    Notification::new(methods::SESSION_EVENT).with_params(value)
                })
                .await;
        } else if bubble_to_parent
            && let Some(parent_id) = self.parent_session_id()
            && parent_id != self.session_id
            && matches!(
                params.event,
                SessionEvent::InteractionPending { .. }
                    | SessionEvent::InteractionResolved { .. }
                    | SessionEvent::SubsessionUpdated { .. }
            )
        {
            let value = serde_json::to_value(&params).expect("session event params serialize");
            let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
            self.ownership
                .broadcast_to_sessions(&self.session_id, &parent_id, notification)
                .await;
        } else {
            let value = serde_json::to_value(&params).expect("session event params serialize");
            let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
            self.ownership
                .broadcast(&self.session_id, notification)
                .await;
        }
    }

    /// Shares the server-wide per-child forwarded-event sequence map so
    /// `session/history` on any connection and every runtime observe the same
    /// cursor watermark.
    pub(crate) fn with_child_event_seqs(
        mut self,
        child_event_seqs: Arc<std::sync::Mutex<HashMap<String, u64>>>,
    ) -> Self {
        self.child_event_seqs = child_event_seqs;
        self
    }

    /// Assigns the next per-child forwarded-event sequence synchronously and
    /// builds the notification params without sending it yet. Callers run this
    /// under the server-wide child-event serializer lock together with the
    /// message persistence it covers, so a `session/history` snapshot cannot
    /// observe the message without the cursor or vice versa.
    pub fn prepare_child_event(
        &self,
        child_session_id: &str,
        event: SessionEvent,
    ) -> Option<SessionEventParams> {
        if self.is_closed() {
            return None;
        }
        let seq = {
            let mut seqs = self
                .child_event_seqs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let next = seqs.entry(child_session_id.to_string()).or_insert(0);
            *next += 1;
            *next
        };
        let (execution, frame) = event_correlation(child_session_id, None, &event);
        Some(SessionEventParams {
            session_id: child_session_id.to_string(),
            log_epoch: self.log_epoch,
            seq,
            event_id: Uuid::new_v4().simple().to_string(),
            timestamp: now_unix_ms(),
            execution: Some(execution),
            frame: Some(frame),
            event,
        })
    }

    /// Enqueues a previously prepared forwarded child event notification.
    pub async fn send_child_event(&self, params: SessionEventParams) {
        if self.is_closed() {
            return;
        }
        let transient = params.event.is_transient();
        let value = serde_json::to_value(&params).expect("session event params serialize");
        let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
        if transient {
            self.ownership
                .broadcast_transient(&self.session_id, notification);
        } else {
            self.ownership
                .broadcast(&self.session_id, notification)
                .await;
        }
    }

    /// Emits a forwarded child/subagent event as a `session/event`
    /// notification whose envelope carries `child_session_id`. Child events
    /// are not journaled and do not advance the parent session's `seq`; each
    /// child has its own monotonic forwarded-event sequence.
    pub async fn emit_child_event(&self, child_session_id: &str, event: SessionEvent) {
        if let Some(params) = self.prepare_child_event(child_session_id, event) {
            self.send_child_event(params).await;
        }
    }

    /// Forwarded-event sequence watermark for `child_session_id`; events with
    /// `seq` at or below it have already been forwarded to this connection.
    pub fn child_event_cursor(&self, child_session_id: &str) -> Option<u64> {
        self.child_event_seqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(child_session_id)
            .copied()
    }

    /// Shares a runtime-scoped outbound-close token (used by standalone tests
    /// that bind a runtime directly to one connection).
    #[allow(dead_code)]
    pub(crate) fn with_outbound_cancel(mut self, cancel: CancellationToken) -> Self {
        self.outbound_close = cancel;
        self
    }

    /// Emits an authoritative replacement of the session's queued inputs while
    /// the caller holds the runtime state lock.
    pub async fn emit_queued_inputs_locked(&self, state: &mut RuntimeState) {
        let items = state.queued_input_items();
        self.emit_locked(state, SessionEvent::QueuedInputsUpdated { items })
            .await;
    }

    /// Replaces session metadata and emits `state_changed` only when the
    /// visible info changed. Callers hold the state lock.
    pub async fn update_info_locked(&self, state: &mut RuntimeState, info: SessionInfo) {
        if state.info == info {
            return;
        }
        state.info = info.clone();
        self.emit_locked(state, SessionEvent::StateChanged { info })
            .await;
    }

    /// Marks the runtime as being deleted; new prompts and reloads must reject
    /// it while deletion cleanup is in progress.
    pub fn mark_deleting(&self) {
        self.deleting.store(true, Ordering::SeqCst);
    }

    pub fn is_deleting(&self) -> bool {
        self.deleting.load(Ordering::SeqCst)
    }

    /// Marks the runtime as deleted so late turn events are dropped.
    pub fn mark_deleted(&self) {
        self.deleted.store(true, Ordering::SeqCst);
    }

    pub fn is_deleted(&self) -> bool {
        self.deleted.load(Ordering::SeqCst)
    }

    /// Marks the runtime as detached by `session/unsubscribe` so late events
    /// from in-flight work are not forwarded to the connection.
    pub fn mark_unsubscribed(&self) {
        self.unsubscribed.store(true, Ordering::SeqCst);
    }

    pub fn is_unsubscribed(&self) -> bool {
        self.unsubscribed.load(Ordering::SeqCst)
    }

    /// True when the runtime no longer accepts new work: deleted, deleting,
    /// detached from the connection, or its connection is shutting down.
    pub(crate) fn is_closed(&self) -> bool {
        self.is_deleted()
            || self.is_deleting()
            || self.is_unsubscribed()
            || self.outbound_close.is_cancelled()
    }

    /// Stops durable journal writes for a deleted or unsubscribed session so
    /// late turn events cannot recreate files after deletion.
    pub fn close_journal(&self) {
        if let Some(journal) = &self.journal {
            journal.close();
        }
    }

    pub fn is_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    pub fn set_killed(&self, killed: bool) {
        self.killed.store(killed, Ordering::SeqCst);
    }

    pub fn is_narrowed_child(&self) -> bool {
        self.narrowed_child.load(Ordering::SeqCst)
    }

    pub fn set_narrowed_child(&self, narrowed: bool) {
        self.narrowed_child.store(narrowed, Ordering::SeqCst);
    }

    pub fn parent_session_id(&self) -> Option<String> {
        self.parent_session_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_parent_session_id(&self, parent_session_id: Option<String>) {
        *self
            .parent_session_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = parent_session_id;
    }

    pub fn source_label(&self) -> Option<String> {
        self.source_label
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_source_label(&self, label: Option<String>) {
        *self
            .source_label
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = label;
    }

    pub fn pause_reason(&self) -> Option<String> {
        self.pause_reason
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_pause_reason(&self, reason: Option<String>) {
        *self
            .pause_reason
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = reason;
    }

    pub fn subsession_descriptor(&self) -> Option<SubsessionDescriptor> {
        self.subsession
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_subsession_descriptor(&self, descriptor: Option<SubsessionDescriptor>) {
        *self
            .subsession
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = descriptor;
    }

    pub fn child_subsession_descriptors(&self) -> Vec<SubsessionDescriptor> {
        self.child_subsessions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_child_subsession_descriptors(&self, descriptors: Vec<SubsessionDescriptor>) {
        *self
            .child_subsessions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = descriptors;
    }

    pub fn subsession_control(&self) -> Option<Arc<dyn crate::backend::SubsessionControl>> {
        self.subsession_control
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_subsession_control(
        &self,
        handle: Option<Arc<dyn crate::backend::SubsessionControl>>,
    ) {
        *self
            .subsession_control
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
    }

    pub fn task_control(&self) -> Option<Arc<dyn crate::TaskControl>> {
        self.task_control
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_task_control(&self, handle: Option<Arc<dyn crate::TaskControl>>) {
        *self
            .task_control
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = handle;
    }

    /// Updates cached `(background_tasks, subagents)` counts without locking.
    pub fn set_cached_active_work(&self, background_tasks: usize, subagents: usize) {
        self.cached_background_tasks
            .store(background_tasks, Ordering::SeqCst);
        self.cached_subagents.store(subagents, Ordering::SeqCst);
    }

    /// Reads cached `(background_tasks, subagents)` counts without locking.
    pub fn cached_active_work(&self) -> (usize, usize) {
        (
            self.cached_background_tasks.load(Ordering::SeqCst),
            self.cached_subagents.load(Ordering::SeqCst),
        )
    }

    /// Synchronously emits a live transient session event stamped with the
    /// latest durable sequence counter without acquiring the async state lock.
    pub fn emit_transient_sync(&self, event: SessionEvent) {
        debug_assert!(event.is_transient());
        if self.is_deleted() || self.is_unsubscribed() || self.outbound_close.is_cancelled() {
            return;
        }
        let seq = self.last_seq.load(Ordering::SeqCst);
        let (execution, frame) = event_correlation(&self.session_id, None, &event);
        let params = SessionEventParams {
            session_id: self.session_id.clone(),
            log_epoch: self.log_epoch,
            seq,
            event_id: Uuid::new_v4().simple().to_string(),
            timestamp: now_unix_ms(),
            execution: Some(execution),
            frame: Some(frame),
            event,
        };
        let value = serde_json::to_value(&params).expect("session event params serialize");
        let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
        self.ownership
            .broadcast_transient(&self.session_id, notification);
    }

    /// Current emission revision for `task_id`.
    pub fn task_event_rev(&self, task_id: &str) -> u64 {
        self.task_event_revisions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(task_id)
            .copied()
            .unwrap_or(0)
    }

    /// Emits a transient `task_updated` event followed by `active_work_updated`
    /// with refreshed active task counts.
    pub fn emit_task_updated_sync(&self, task: loom_protocol::tasks::TaskDescriptor) {
        {
            let mut revs = self
                .task_event_revisions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = revs.entry(task.id.clone()).or_insert(0);
            *entry = entry.wrapping_add(1);
        }
        let background_tasks = self
            .task_control()
            .map(|control| {
                control
                    .list_tasks()
                    .iter()
                    .filter(|item| crate::is_active_task_state(&item.state))
                    .count()
            })
            .unwrap_or_else(|| self.cached_background_tasks.load(Ordering::SeqCst));
        self.cached_background_tasks
            .store(background_tasks, Ordering::SeqCst);
        let subagents = self.cached_subagents.load(Ordering::SeqCst);
        self.emit_transient_sync(SessionEvent::TaskUpdated { task });
        self.emit_transient_sync(SessionEvent::ActiveWorkUpdated {
            active_work: loom_protocol::results::ActiveBackgroundWork {
                background_tasks,
                subagents,
            },
        });
    }

    /// Updates cached active subagent count and emits a transient
    /// `active_work_updated` event.
    pub fn emit_subagent_active_work_sync(&self, subagents: usize) {
        let background_tasks = self
            .task_control()
            .map(|control| {
                control
                    .list_tasks()
                    .iter()
                    .filter(|item| crate::is_active_task_state(&item.state))
                    .count()
            })
            .unwrap_or_else(|| self.cached_background_tasks.load(Ordering::SeqCst));
        self.set_cached_active_work(background_tasks, subagents);
        self.emit_transient_sync(SessionEvent::ActiveWorkUpdated {
            active_work: loom_protocol::results::ActiveBackgroundWork {
                background_tasks,
                subagents,
            },
        });
    }

    pub fn extension_content_drainer(&self) -> Option<crate::backend::ExtensionContentDrainer> {
        self.extension_content_drainer
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_extension_content_drainer(
        &self,
        drainer: Option<crate::backend::ExtensionContentDrainer>,
    ) {
        *self
            .extension_content_drainer
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = drainer;
    }

    /// Refreshes cached subsession/lifecycle metadata from a locked backend.
    pub fn sync_from_backend(&self, backend: &dyn SessionBackend) {
        let subsession = backend.subsession_descriptor();
        let child_subsessions = backend.child_subsession_descriptors();
        let killed =
            backend.is_killed() || subsession.as_ref().is_some_and(|d| d.state.is_killed());
        let pause_reason = backend
            .pause_reason()
            .or_else(|| subsession.as_ref().and_then(|d| d.pause_reason.clone()));
        self.set_killed(killed);
        self.set_narrowed_child(backend.is_narrowed_child());
        self.set_pause_reason(pause_reason);
        if let Some(desc) = &subsession {
            self.set_parent_session_id(Some(desc.parent_session_id.clone()));
            self.set_source_label(Some(desc.label.clone()));
        }
        self.set_subsession_descriptor(subsession);
        self.set_child_subsession_descriptors(child_subsessions);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_protocol::SessionEvent;
    use loom_session::FileSessionStore;

    #[tokio::test]
    async fn new_runtime_clamps_zero_journal_limit_to_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let (outbound, _rx) = mpsc::channel(4);
        let shared = RuntimeShared::new("session-1".to_string(), store, outbound, 0);
        shared
            .emit(SessionEvent::AgentEnd {
                reason: loom_core::AgentEndReason::Completed,
            })
            .await;
        let state = shared.state.lock().await;
        assert_eq!(
            state.journal.len(),
            1,
            "bounded journal must retain one event"
        );
        assert_eq!(state.seq, 1);
    }

    #[tokio::test]
    async fn unsubscribed_runtime_drops_events_and_journal_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
        let (outbound, mut rx) = mpsc::channel(4);
        let shared = RuntimeShared::new("session-1".to_string(), store, outbound, 8);
        shared.mark_unsubscribed();
        assert!(shared.is_unsubscribed());
        shared
            .emit(SessionEvent::AgentEnd {
                reason: loom_core::AgentEndReason::Completed,
            })
            .await;
        {
            let state = shared.state.lock().await;
            assert_eq!(state.seq, 0);
            assert!(state.journal.is_empty());
        }
        assert!(rx.try_recv().is_err(), "unsubscribed runtime must not emit");
    }
}
