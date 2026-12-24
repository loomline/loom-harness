use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use loom_core::{
    AgentInput, CancellationToken, InteractionResolution, LoomError, Message, PermissionDecision,
};
use loom_protocol::methods;
use loom_protocol::results::{
    ActiveBackgroundWork, CommandInfo, ExtensionInfo, ModelSummary, ResourceDiagnosticInfo,
    SNAPSHOT_MESSAGE_LIMIT, SnapshotMessage,
};
use loom_protocol::ui_descriptors::{
    ClientUiCapabilities, UiDescriptor, UiRenderDescriptor, UiResourceDeclaration,
    validate_ui_descriptors, validate_ui_render_descriptors,
};
use loom_protocol::{
    ActiveTurn, ContextUsage, Notification, SessionEvent, SessionEventParams, SessionInfo,
    SessionStatus, SessionUsageSummary, Snapshot,
};
use loom_session::{EntryKind, Session, SessionStore};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use uuid::Uuid;

use crate::backend::{ApprovalRecorder, RememberedApproval, SessionBackend, SteerSink};
use crate::extension_ui::{
    ExtensionUiShared, filter_descriptors_for_client, filter_resources_for_client,
};
use crate::journal::JournalFile;
use crate::ownership::{
    IdempotencyCache, SessionOwnershipRegistry, apply_interaction_timeout, event_correlation,
};
use crate::server::Outbound;

/// Process-global epoch source; every newly registered session runtime gets a
/// unique epoch so clients can detect a restarted server (and reset journals).
static NEXT_LOG_EPOCH: AtomicU64 = AtomicU64::new(1);

fn next_log_epoch() -> u64 {
    NEXT_LOG_EPOCH.fetch_add(1, Ordering::SeqCst)
}

fn now_unix_ms() -> u64 {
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
}

/// A synthesized user message awaiting persistence in the session store.
#[derive(Debug, Clone)]
pub struct PendingUserMessage {
    pub message: Message,
    /// Occurrences of `message` in the store projection when this synthetic
    /// message was emitted, before the backend persisted this copy.
    pub persisted_before: usize,
    /// True when the wake input is already represented by a persisted
    /// `SubagentNotification` entry; reconciliation matches it against
    /// notification entries instead of counting plain user-message copies.
    pub entry_backed: bool,
}

/// Compares two transcript messages for pending-message reconciliation
/// ignoring provenance, which the session projection stamps onto extension
/// inputs after the synthetic client message was emitted.
pub(crate) fn messages_match(left: &Message, right: &Message) -> bool {
    left.role == right.role
        && left.content == right.content
        && left.stop_reason == right.stop_reason
        && left.usage == right.usage
        && left.provider == right.provider
        && left.model == right.model
}

/// Drops pending synthetic user messages that are now present in the store
/// projection, matching by per-message occurrence counts so identical
/// duplicate prompts stay distinct from copies persisted earlier. Entry-backed
/// messages match one-to-one against persisted entry-projected messages
/// (subagent notifications and extension inputs).
pub fn reconcile_pending_user_messages(
    pending: Vec<PendingUserMessage>,
    store_messages: &[Message],
    notification_messages: &[Message],
) -> Vec<PendingUserMessage> {
    let mut remaining = Vec::new();
    let mut matched: Vec<(Message, usize)> = Vec::new();
    let mut matched_notifications: Vec<(Message, usize)> = Vec::new();
    for entry in pending {
        if entry.entry_backed {
            let notification_count = notification_messages
                .iter()
                .filter(|candidate| messages_match(candidate, &entry.message))
                .count();
            let already_matched = matched_notifications
                .iter()
                .find(|(message, _)| messages_match(message, &entry.message))
                .map(|(_, count)| *count)
                .unwrap_or(0);
            if notification_count > already_matched {
                match matched_notifications
                    .iter_mut()
                    .find(|(message, _)| messages_match(message, &entry.message))
                {
                    Some((_, count)) => *count += 1,
                    None => matched_notifications.push((entry.message.clone(), 1)),
                }
            } else {
                remaining.push(entry);
            }
            continue;
        }
        let store_count = store_messages
            .iter()
            .filter(|candidate| messages_match(candidate, &entry.message))
            .count();
        let already_matched = matched
            .iter()
            .find(|(message, _)| messages_match(message, &entry.message))
            .map(|(_, count)| *count)
            .unwrap_or(0);
        if store_count > entry.persisted_before.saturating_add(already_matched) {
            match matched
                .iter_mut()
                .find(|(message, _)| messages_match(message, &entry.message))
            {
                Some((_, count)) => *count += 1,
                None => matched.push((entry.message.clone(), 1)),
            }
        } else {
            remaining.push(entry);
        }
    }
    remaining
}

const SESSION_NAME_NAMESPACE: &str = "session";

/// Latest display name recorded on the session's custom metadata entries.
pub(crate) fn latest_session_name(session: &Session) -> Option<String> {
    let mut name = None;
    for entry in &session.entries {
        if let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
            && namespace == SESSION_NAME_NAMESPACE
            && let Some(value) = data.get("name").and_then(serde_json::Value::as_str)
        {
            name = Some(value.to_string());
        }
    }
    name
}

/// Latest model recorded on the current branch: a `ModelChange` entry, or the
/// model on the latest usage record when the session never switched models.
pub(crate) fn latest_session_model(session: &Session) -> Option<String> {
    let path = session.current_path().ok();
    let entries: Vec<&loom_session::SessionEntry> = match path {
        Some(path) => path,
        None => session.entries.iter().collect(),
    };
    entries
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, .. } => Some(model.clone()),
            EntryKind::Usage {
                model: Some(model), ..
            } => Some(model.clone()),
            _ => None,
        })
}

/// Applies backend-reported context fields to session metadata.
pub(crate) fn apply_context_info(
    info: &mut SessionInfo,
    context_window: Option<u64>,
    context_usage: Option<ContextUsage>,
) {
    info.context = context_usage;
    if let (Some(window), Some(context)) = (context_window, info.context.as_mut()) {
        context.context_window = window;
    }
}

/// Client-visible projected messages paired with entry-backed synthetic
/// messages (projections from non-`Message` entries). Entry-backed pending
/// wake inputs reconcile against the synthetic set without app-server knowing
/// host entry conventions.
pub(crate) fn projected_store_state(
    session: &Session,
) -> Result<(Vec<Message>, Vec<Message>), LoomError> {
    let entries = session.project_client_entries()?;
    let kinds: HashMap<&str, &EntryKind> = session
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), &entry.kind))
        .collect();
    let mut messages = Vec::with_capacity(entries.len());
    let mut synthetic = Vec::new();
    for (entry_id, message) in entries {
        let entry_backed = entry_id
            .as_deref()
            .and_then(|entry_id| kinds.get(entry_id).copied())
            .is_some_and(|kind| !matches!(kind, EntryKind::Message { .. }));
        if entry_backed {
            synthetic.push(message.clone());
        }
        messages.push(message);
    }
    Ok((messages, synthetic))
}

/// Persisted entry-backed projected messages matched one-to-one with
/// entry-backed pending wake inputs.
pub(crate) fn notification_messages(
    session: &Session,
    entries: &[(Option<String>, Message)],
) -> Vec<Message> {
    let kinds: HashMap<&str, &EntryKind> = session
        .entries
        .iter()
        .map(|entry| (entry.id.as_str(), &entry.kind))
        .collect();
    entries
        .iter()
        .filter(|(entry_id, _)| {
            entry_id
                .as_deref()
                .and_then(|entry_id| kinds.get(entry_id).copied())
                .is_some_and(|kind| !matches!(kind, EntryKind::Message { .. }))
        })
        .map(|(_, message)| message.clone())
        .collect()
}

pub struct RuntimeState {
    /// Fixed for the lifetime of this runtime unless restored from a durable
    /// journal. A process restart without a durable journal (or a new runtime
    /// for a reloaded session) yields a fresh epoch, which makes clients fall
    /// back to a snapshot instead of a stale cursor.
    pub log_epoch: u64,
    /// Durable log sequence: incremented only for persisted events.
    pub seq: u64,
    pub journal: VecDeque<SessionEventParams>,
    pub model: Option<String>,
    pub usage: Option<SessionUsageSummary>,
    pub active: Option<ActiveTurnState>,
    pub follow_ups: VecDeque<QueuedTurn>,
    /// Synthesized user messages whose `message_end` events already advanced
    /// `seq` but which the backend has not persisted to the store yet. Each
    /// entry records how many copies of the same message were already in the
    /// store projection when it was emitted so duplicate prompts can still be
    /// matched to their own persisted copies.
    pub pending_user_messages: Vec<PendingUserMessage>,
    pub waiters: HashMap<String, oneshot::Sender<PermissionDecision>>,
    pub input_waiters: HashMap<String, oneshot::Sender<InteractionResolution>>,
    pub interaction_deadlines: HashMap<String, Instant>,
    pub idempotency: IdempotencyCache,
    pub active_work: (usize, usize),
    pub compacting: bool,
    pub commands: Option<Result<Vec<CommandInfo>, LoomError>>,
    pub resource_diagnostics: Option<Vec<ResourceDiagnosticInfo>>,
    pub extensions: Option<Result<(u64, Vec<ExtensionInfo>), LoomError>>,
    pub models: Option<Vec<ModelSummary>>,
    pub info: SessionInfo,
    pub remembered_approvals: Vec<Arc<dyn RememberedApproval>>,
    pub approval_recorder: Option<Arc<dyn ApprovalRecorder>>,
    pub context_window: Option<u64>,
    /// Latest declarative UI descriptors for the active branch.
    pub ui_descriptors: Vec<UiDescriptor>,
    /// Latest structured render descriptors for the active branch.
    pub ui_render_descriptors: Vec<UiRenderDescriptor>,
    /// Resource declarations supplied by the backend for snapshots.
    pub ui_resources: Vec<UiResourceDeclaration>,
}

/// Request for the turn task to drain pending events and pause polling the
/// backend so a snapshot can be taken at a consistent seq/message boundary.
pub struct PauseRequest {
    pub ack: oneshot::Sender<()>,
    pub release: oneshot::Receiver<()>,
}

/// Releases a paused turn task on drop.
pub struct TurnPauseGuard {
    release: Option<oneshot::Sender<()>>,
}

impl Drop for TurnPauseGuard {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

pub struct ActiveTurnState {
    pub turn_id: String,
    /// True when this turn was started by a backend wake input rather than an
    /// external prompt; the turn task calls `run_wake_turn` instead of
    /// `run_turn`.
    pub wake: bool,
    pub cancel: CancellationToken,
    pub index: Arc<AtomicUsize>,
    pub steer: Option<Box<dyn SteerSink>>,
    pub pending_steers: Vec<AgentInput>,
    /// Cleared once the backend turn ends (`AgentEnd` observed or `run_turn`
    /// returned) while cleanup/follow-up promotion still owns the active slot.
    pub accepting_steer: bool,
    /// Task handle for the active turn so `session/delete` can cancel and
    /// await/abort it before removing session storage.
    pub task: Option<tokio::task::JoinHandle<()>>,
    /// Pause channel for consistent snapshots taken during a running turn.
    pub pause: Option<mpsc::UnboundedSender<PauseRequest>>,
}

impl ActiveTurnState {
    pub fn new(turn_id: String, wake: bool) -> Self {
        Self {
            turn_id,
            wake,
            cancel: CancellationToken::new(),
            index: Arc::new(AtomicUsize::new(0)),
            steer: None,
            pending_steers: Vec::new(),
            accepting_steer: true,
            task: None,
            pause: None,
        }
    }
}

pub struct QueuedTurn {
    pub turn_id: String,
    pub input: AgentInput,
    /// Preserved across follow-up promotion so a wake turn queued behind an
    /// active or compacting session still runs through `run_wake_turn`.
    pub wake: bool,
    /// Preserved across follow-up promotion so notification-backed wake turns
    /// do not synthesize a second user message.
    pub entry_backed: bool,
}

pub struct SessionRuntime {
    pub(crate) shared: Arc<RuntimeShared>,
    pub(crate) backend: AsyncMutex<Box<dyn SessionBackend>>,
    pub(crate) extension_ui: Option<Arc<ExtensionUiShared>>,
    pub(crate) extensions_enabled: bool,
    /// Connection-scoped listener tasks owned by this runtime. Shutdown aborts
    /// them explicitly so no background task outlives the connection.
    pub(crate) background_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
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
        Self::assemble(
            session_id,
            store,
            ownership,
            outbound_close,
            max_journal_events.max(1),
            None,
            None,
            next_log_epoch(),
            0,
            VecDeque::new(),
            None,
        )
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
        Ok(Self::assemble(
            session_id,
            store,
            ownership,
            CancellationToken::new(),
            max_journal_events,
            model,
            usage,
            log_epoch,
            seq,
            entries,
            journal,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(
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
    ) -> Self {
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
                usage,
                active: None,
                follow_ups: VecDeque::new(),
                pending_user_messages: Vec::new(),
                waiters: HashMap::new(),
                input_waiters: HashMap::new(),
                interaction_deadlines: HashMap::new(),
                idempotency: IdempotencyCache::default(),
                active_work: (0, 0),
                compacting: false,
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
            }),
            interaction_lock: AsyncMutex::new(()),
            max_journal_events,
            journal: journal_file,
            deleted: AtomicBool::new(false),
            deleting: AtomicBool::new(false),
            unsubscribed: AtomicBool::new(false),
            child_event_seqs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            user_input_pending: Arc::new(AtomicBool::new(false)),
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
                .active
                .as_ref()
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
        if self.is_deleted() || self.is_unsubscribed() || self.outbound_close.is_cancelled() {
            return;
        }
        if let Some(context) = event_context(&event) {
            state.info.context = Some(context.clone());
        }
        let transient = event.is_transient();
        if !transient {
            state.seq += 1;
        }
        let seq = state.seq;
        let active_turn_id = state.active.as_ref().map(|active| active.turn_id.as_str());
        let (execution, frame) = event_correlation(&self.session_id, active_turn_id, &event);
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
                let _ = journal.record(&params, &state.journal);
            }
        }
        let value = serde_json::to_value(&params).expect("session event params serialize");
        let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
        self.ownership
            .broadcast(&self.session_id, notification)
            .await;
    }

    /// Shares the connection's per-child forwarded-event sequence map so
    /// `session/history` and every runtime on the connection observe the same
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
    /// under the connection's child-event serializer lock together with the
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
        let value = serde_json::to_value(&params).expect("session event params serialize");
        let notification = Notification::new(methods::SESSION_EVENT).with_params(value);
        self.ownership
            .broadcast(&self.session_id, notification)
            .await;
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
}

impl SessionRuntime {
    /// Pauses the active turn after it drains already-emitted core events, so
    /// a snapshot taken while holding the returned guard cannot include a
    /// store message whose `message_end` event is still queued for emission.
    pub async fn pause_active_turn(&self) -> Option<TurnPauseGuard> {
        let sender = {
            let state = self.shared.state.lock().await;
            state
                .active
                .as_ref()
                .and_then(|active| active.pause.clone())
        }?;
        let (ack_tx, ack_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        if sender
            .send(PauseRequest {
                ack: ack_tx,
                release: release_rx,
            })
            .is_err()
        {
            return None;
        }
        if ack_rx.await.is_err() {
            return None;
        }
        Some(TurnPauseGuard {
            release: Some(release_tx),
        })
    }

    /// Builds a snapshot from the locked runtime state; callers hold the state
    /// lock so the snapshot is consistent with journal/seq.
    pub fn snapshot_locked(&self, state: &mut RuntimeState) -> Result<Snapshot, LoomError> {
        let session = self.shared.store.load(&self.shared.session_id)?;
        let mut entries = session.project_client_entries()?;
        let entry_snapshot = entries.clone();
        let store_messages: Vec<Message> =
            entries.iter().map(|(_, message)| message.clone()).collect();
        // A synthesized user message_end may have advanced seq before the
        // backend persisted the input. Keep those messages in the snapshot so
        // every message covered by snapshot.seq is present, dropping them once
        // the store projection contains the matching persisted copy.
        let synthetic = notification_messages(&session, &entry_snapshot);
        let pending = reconcile_pending_user_messages(
            std::mem::take(&mut state.pending_user_messages),
            &store_messages,
            &synthetic,
        );
        // Bound persisted transcript messages so snapshots stay small; older
        // pages are fetched through `session/history` using `history_cursor`.
        let history_cursor = if entries.len() > SNAPSHOT_MESSAGE_LIMIT {
            let start = entries.len() - SNAPSHOT_MESSAGE_LIMIT;
            let cursor = entries[start].0.clone();
            entries.drain(..start);
            cursor
        } else {
            None
        };
        let mut messages: Vec<SnapshotMessage> = entries
            .into_iter()
            .map(|(entry_id, message)| SnapshotMessage { entry_id, message })
            .collect();
        state.pending_user_messages = pending.clone();
        for entry in pending {
            messages.push(SnapshotMessage {
                entry_id: None,
                message: entry.message,
            });
        }
        let now = Instant::now();
        let pending_interactions = loom_session::pending_interactions(&session)?
            .into_iter()
            .filter_map(|interaction| {
                let deadline = state.interaction_deadlines.get(&interaction.id).copied();
                let interaction = if interaction.session_id.is_none() {
                    interaction.with_session_id(&self.shared.session_id)
                } else {
                    interaction
                };
                apply_interaction_timeout(interaction, deadline, now)
            })
            .collect();
        let extension_states = extension_state_snapshots(&session)?;
        let capabilities = self
            .extension_ui
            .as_ref()
            .map(|ui| ui.capabilities())
            .unwrap_or_else(ClientUiCapabilities::none);
        let (ui_descriptors, ui_render_descriptors) = filter_descriptors_for_client(
            &capabilities,
            state.ui_descriptors.clone(),
            state.ui_render_descriptors.clone(),
        );
        let ui_resources =
            merged_ui_resources(state, self.extension_ui.as_ref(), &self.shared.session_id);
        let (background_tasks, subagents) = self
            .backend
            .try_lock()
            .map(|backend| backend.active_work())
            .unwrap_or(state.active_work);
        state.active_work = (background_tasks, subagents);
        Ok(Snapshot {
            session_id: self.shared.session_id.clone(),
            log_epoch: state.log_epoch,
            seq: state.seq,
            commit_seq: session.commit_seq,
            writer_epoch: session.writer_epoch,
            branch_id: Some(session.branch_id.clone()),
            head: session.leaf.clone(),
            status: if state.active.is_some() {
                SessionStatus::Running
            } else {
                SessionStatus::Idle
            },
            active_turn: state.active.as_ref().map(|active| ActiveTurn {
                turn_id: active.turn_id.clone(),
                index: active.index.load(Ordering::SeqCst),
            }),
            active_work: Some(ActiveBackgroundWork {
                background_tasks,
                subagents,
            }),
            info: state.info.clone(),
            messages,
            history_cursor,
            pending_interactions,
            usage: state.usage.clone(),
            extension_states,
            ui_descriptors,
            ui_render_descriptors,
            ui_resources,
        })
    }
}

pub(crate) fn extension_state_snapshots(
    session: &Session,
) -> Result<Vec<loom_protocol::ExtensionStateSnapshot>, LoomError> {
    Ok(loom_session::extension_states(session)?
        .into_iter()
        .map(|state| loom_protocol::ExtensionStateSnapshot {
            extension: state.extension,
            key: state.key,
            revision: state.revision,
            value: state.value,
            status: state
                .status
                .map(|status| loom_protocol::ExtensionStateStatus {
                    text: status.text,
                    level: match status.level {
                        loom_session::ExtensionStateLevel::Info => {
                            loom_protocol::ExtensionStateLevel::Info
                        }
                        loom_session::ExtensionStateLevel::Warning => {
                            loom_protocol::ExtensionStateLevel::Warning
                        }
                        loom_session::ExtensionStateLevel::Error => {
                            loom_protocol::ExtensionStateLevel::Error
                        }
                        loom_session::ExtensionStateLevel::Success => {
                            loom_protocol::ExtensionStateLevel::Success
                        }
                    },
                }),
        })
        .collect())
}

/// Emits backend extension state updates as replayable events while the
/// caller holds the runtime state lock, preserving seq order.
pub(crate) async fn emit_extension_state_updates_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    updates: Vec<loom_protocol::ExtensionStateSnapshot>,
) {
    for update in updates {
        shared
            .emit_locked(
                state,
                SessionEvent::ExtensionState {
                    extension: update.extension,
                    key: update.key,
                    revision: update.revision,
                    value: update.value,
                    status: update.status,
                },
            )
            .await;
    }
}

/// Sorts descriptors deterministically by their protocol keys and validates
/// bounds; invalid updates are dropped fail-closed.
pub(crate) fn normalize_ui_state(
    descriptors: Vec<UiDescriptor>,
    mut render_descriptors: Vec<UiRenderDescriptor>,
) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
    let mut descriptors = descriptors;
    descriptors.sort_by(|left, right| {
        (left.extension.as_str(), left.id.as_str())
            .cmp(&(right.extension.as_str(), right.id.as_str()))
    });
    render_descriptors.sort_by(|left, right| {
        (
            left.extension.as_str(),
            left.kind.as_str(),
            left.custom_type.as_str(),
        )
            .cmp(&(
                right.extension.as_str(),
                right.kind.as_str(),
                right.custom_type.as_str(),
            ))
    });
    if validate_ui_descriptors(&descriptors).is_err() {
        return None;
    }
    if validate_ui_render_descriptors(&render_descriptors).is_err() {
        return None;
    }
    Some((descriptors, render_descriptors))
}

pub(crate) async fn emit_ui_descriptor_updates_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    extension_ui: Option<&Arc<ExtensionUiShared>>,
    update: Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)>,
) {
    let Some((descriptors, render_descriptors)) = update else {
        return;
    };
    let Some((descriptors, render_descriptors)) =
        normalize_ui_state(descriptors, render_descriptors)
    else {
        return;
    };
    state.ui_descriptors = descriptors.clone();
    state.ui_render_descriptors = render_descriptors.clone();
    let capabilities = extension_ui
        .map(|ui| ui.capabilities())
        .unwrap_or_else(ClientUiCapabilities::none);
    if !capabilities.is_enabled() {
        return;
    }
    let (descriptors, render_descriptors) =
        filter_descriptors_for_client(&capabilities, descriptors, render_descriptors);
    shared
        .emit_locked(
            state,
            SessionEvent::UiDescriptors {
                descriptors,
                render_descriptors,
            },
        )
        .await;
}

/// Merges backend- and broker-declared `ui://` resources sorted by URI and
/// filtered to the connected client's negotiated capabilities.
pub(crate) fn merged_ui_resources(
    state: &RuntimeState,
    extension_ui: Option<&Arc<ExtensionUiShared>>,
    session_id: &str,
) -> Vec<UiResourceDeclaration> {
    let capabilities = extension_ui
        .map(|ui| ui.capabilities())
        .unwrap_or_else(ClientUiCapabilities::none);
    let mut ui_resources = state.ui_resources.clone();
    if let Some(extension_ui) = extension_ui {
        ui_resources.extend(extension_ui.ui_resources(session_id));
    }
    ui_resources.sort_by(|left, right| left.uri.cmp(&right.uri));
    ui_resources.dedup_by(|left, right| left.uri == right.uri);
    filter_resources_for_client(&capabilities, ui_resources)
}

/// Emits a full `ui_resources` replacement event when the client negotiated
/// rich UI resource support.
pub(crate) async fn emit_ui_resources_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    extension_ui: Option<&Arc<ExtensionUiShared>>,
) {
    let capabilities = extension_ui
        .map(|ui| ui.capabilities())
        .unwrap_or_else(ClientUiCapabilities::none);
    if !capabilities.supports_resources() {
        return;
    }
    let ui_resources = merged_ui_resources(state, extension_ui, &shared.session_id);
    shared
        .emit_locked(state, SessionEvent::UiResources { ui_resources })
        .await;
}

fn event_context(event: &SessionEvent) -> Option<&ContextUsage> {
    match event {
        SessionEvent::MessageEnd { context, .. }
        | SessionEvent::TurnEnd { context, .. }
        | SessionEvent::CompactionEnd { context, .. } => context.as_ref(),
        _ => None,
    }
}

/// Evicts the oldest retained durable events so the replay window stays within
/// `max` events.
fn trim_journal(state: &mut RuntimeState, max: usize) {
    while state.journal.len() > max {
        state.journal.pop_front();
    }
}

/// Resolves every persisted pending interaction as denied when a session is
/// loaded/resumed after an interruption. No historical events are emitted for
/// these resolutions; the client only observes them through the snapshot.
pub fn resolve_stale_pending(
    store: &dyn SessionStore,
    session_id: &str,
) -> Result<usize, LoomError> {
    let session = store.load(session_id)?;
    let pending = loom_session::pending_interactions(&session)?;
    let mut resolved = 0;
    for interaction in pending {
        loom_session::resolve_interaction(
            store,
            session_id,
            &interaction.id,
            InteractionResolution::denied(Some("session resumed after interruption".into())),
        )?;
        resolved += 1;
    }
    Ok(resolved)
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
