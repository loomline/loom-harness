use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Weak};
use std::time::Instant;

use loom_core::{AgentInput, CancellationToken, LoomError, Message, PermissionDecision};
use loom_protocol::jsonrpc::RpcError;
use loom_protocol::results::{CommandInfo, ExtensionInfo, ModelSummary, ResourceDiagnosticInfo};
use loom_protocol::ui_descriptors::{UiDescriptor, UiRenderDescriptor, UiResourceDeclaration};
use loom_protocol::{
    ContextUsage, SessionEvent, SessionEventParams, SessionInfo, SessionUsageSummary,
};
use loom_session::{EntryKind, Session};
use tokio::sync::{mpsc, oneshot};

use crate::backend::{ApprovalRecorder, RememberedApproval, SteerSink};
use crate::ownership::IdempotencyCache;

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

/// Latest display name recorded on the session's active branch metadata.
pub(crate) fn latest_session_name(session: &Session) -> Option<String> {
    loom_session::session_name(session)
}

/// Maximum number of extension content entry IDs remembered for snapshot-boundary
/// deduplication.
pub(crate) const SEEN_EXTENSION_CONTENT_ID_CAPACITY: usize = 2048;

/// Bounded FIFO set of entry IDs used to suppress duplicate extension content
/// notifications across snapshot boundaries without unbounded memory growth.
#[derive(Debug, Clone)]
pub(crate) struct BoundedIdSet {
    capacity: usize,
    order: VecDeque<String>,
    entries: HashSet<String>,
}

impl Default for BoundedIdSet {
    fn default() -> Self {
        Self::new(SEEN_EXTENSION_CONTENT_ID_CAPACITY)
    }
}

impl BoundedIdSet {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            entries: HashSet::new(),
        }
    }

    pub(crate) fn contains(&self, id: &str) -> bool {
        self.entries.contains(id)
    }

    pub(crate) fn insert(&mut self, id: String) {
        if self.entries.contains(&id) {
            return;
        }
        while self.order.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
        self.order.push_back(id.clone());
        self.entries.insert(id);
    }
}

/// Latest `(model, provider)` pair recorded on the current branch: a
/// `ModelChange` entry, or the model on the latest usage record when the
/// session never switched models (clearing any older provider).
pub(crate) fn latest_session_model_identity(session: &Session) -> (Option<String>, Option<String>) {
    let path = session.current_path().ok();
    let entries: Vec<&loom_session::SessionEntry> = match path {
        Some(path) => path,
        None => session.entries.iter().collect(),
    };
    entries
        .into_iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, provider } => {
                Some((Some(model.clone()), provider.clone()))
            }
            EntryKind::Usage {
                model: Some(model),
                origin,
                ..
            } if origin.is_main() => Some((Some(model.clone()), None)),
            _ => None,
        })
        .unwrap_or((None, None))
}

/// Latest model recorded on the current branch: a `ModelChange` entry, or the
/// model on the latest usage record when the session never switched models.
pub(crate) fn latest_session_model(session: &Session) -> Option<String> {
    latest_session_model_identity(session).0
}

/// Bounded single-line preview of the latest user message on the active branch.
pub(crate) fn latest_user_message_preview(session: &Session, max_chars: usize) -> Option<String> {
    let path = session.current_path().ok();
    let entries: Vec<&loom_session::SessionEntry> = match path {
        Some(path) => path,
        None => session.entries.iter().collect(),
    };
    for entry in entries.into_iter().rev() {
        let EntryKind::Message { message } = &entry.kind else {
            continue;
        };
        if message.role != loom_core::Role::User {
            continue;
        }
        let mut collapsed = String::new();
        for block in &message.content {
            let loom_core::ContentBlock::Text { text } = block else {
                continue;
            };
            for word in text.split_whitespace() {
                if !collapsed.is_empty() {
                    collapsed.push(' ');
                }
                collapsed.push_str(word);
            }
        }
        if collapsed.is_empty() {
            continue;
        }
        if collapsed.chars().count() <= max_chars {
            return Some(collapsed);
        }
        let keep = max_chars.saturating_sub(3);
        let mut truncated: String = collapsed.chars().take(keep).collect();
        if max_chars >= 3 {
            truncated.push_str("...");
        }
        return Some(truncated);
    }
    None
}

pub(crate) fn load_cache_tracker(
    store: &dyn loom_session::SessionStore,
    session_id: &str,
) -> loom_session::CacheMissTracker {
    store
        .load(session_id)
        .ok()
        .and_then(|session| loom_session::cache_miss_tracker(&session).ok())
        .unwrap_or_default()
}

impl super::RuntimeShared {
    pub fn context_event_drainer(&self) -> Option<crate::backend::ContextEventDrainer> {
        self.context_event_drainer
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_context_event_drainer(&self, drainer: Option<crate::backend::ContextEventDrainer>) {
        *self
            .context_event_drainer
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = drainer;
    }

    pub async fn flush_context_events(&self) {
        let Some(drainer) = self.context_event_drainer() else {
            return;
        };
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        let mut state = self.state.lock().await;
        if self.is_deleted() || self.is_unsubscribed() {
            return;
        }
        for event in drainer() {
            self.emit_locked(&mut state, event).await;
        }
    }

    pub(crate) fn load_cache_tracker(&self) -> loom_session::CacheMissTracker {
        load_cache_tracker(self.store.as_ref(), &self.session_id)
    }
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

/// Preserves cached name/model/provider when a refresh omits them, while never
/// carrying a stale provider across a changed model id.
pub(crate) fn merge_runtime_info_identity(state: &mut RuntimeState, info: &mut SessionInfo) {
    if info.name.is_none() {
        info.name = state.info.name.clone();
    }
    if info.model.is_none() {
        info.model = state.model.clone();
        if info.provider.is_none() {
            info.provider = state.provider.clone();
        }
    } else {
        if info.provider.is_none() && info.model == state.model {
            info.provider = state.provider.clone();
        }
        state.model = info.model.clone();
        state.provider = info.provider.clone();
    }
}

/// Client-visible projected messages paired with entry-backed synthetic
/// messages (projections from non-`Message` entries). Entry-backed pending
/// wake inputs reconcile against the synthetic set without app-server knowing
/// host entry conventions.
pub(crate) fn projected_store_state(
    session: &Session,
) -> Result<(Vec<Message>, Vec<Message>), LoomError> {
    let mut entries = session.project_client_entries()?;
    crate::translate::sanitize_projected_messages(&mut entries);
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
    pub provider: Option<String>,
    pub usage: Option<SessionUsageSummary>,
    /// Single authoritative slot for the mutually exclusive operation holding
    /// this session runtime (`Turn`, `Compaction`, `BranchOp`, or `Command`).
    pub(super) exclusive_op: Option<SessionExclusiveOp>,
    pub follow_ups: VecDeque<QueuedTurn>,
    pub(crate) queued_inputs: VecDeque<super::input_queue::TrackedQueuedInput>,
    pub(crate) next_queued_input_seq: u64,
    /// Synthesized user messages whose `message_end` events already advanced
    /// `seq` but which the backend has not persisted to the store yet. Each
    /// entry records how many copies of the same message were already in the
    /// store projection when it was emitted so duplicate prompts can still be
    /// matched to their own persisted copies.
    pub pending_user_messages: Vec<PendingUserMessage>,
    /// Extension content entry IDs already emitted or included in a snapshot,
    /// preventing duplicate live delivery across snapshot boundaries.
    pub(crate) seen_extension_content_ids: BoundedIdSet,
    pub waiters: HashMap<String, oneshot::Sender<PermissionDecision>>,
    pub input_waiters: HashMap<String, oneshot::Sender<crate::broker::InputWaiterOutcome>>,
    pub interaction_deadlines: HashMap<String, Instant>,
    pub idempotency: IdempotencyCache,
    pub active_work: (usize, usize),
    pub commands: Option<Vec<CommandInfo>>,
    pub resource_diagnostics: Option<Vec<ResourceDiagnosticInfo>>,
    pub extensions: Option<(u64, Vec<ExtensionInfo>)>,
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
    /// UI themes advertised by the backend for snapshots and reload diffs.
    pub themes: Vec<loom_protocol::results::ThemeDescriptor>,
    /// Current runtime diagnostics advertised by the backend.
    pub diagnostics: Vec<loom_protocol::DiagnosticEntry>,
}

/// Discriminant for [`SessionExclusiveOp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExclusiveOpKind {
    Turn,
    Compaction,
    BranchOp,
    Command,
}

/// Mutually exclusive operation currently holding a session runtime.
pub(crate) enum SessionExclusiveOp {
    Turn(ActiveTurnState),
    Compaction { cancel: CancellationToken },
    BranchOp { cancel: CancellationToken },
    Command { cancel: CancellationToken },
}

impl SessionExclusiveOp {
    pub(crate) fn kind(&self) -> ExclusiveOpKind {
        match self {
            Self::Turn(_) => ExclusiveOpKind::Turn,
            Self::Compaction { .. } => ExclusiveOpKind::Compaction,
            Self::BranchOp { .. } => ExclusiveOpKind::BranchOp,
            Self::Command { .. } => ExclusiveOpKind::Command,
        }
    }

    pub(crate) fn busy_phrase(&self) -> &'static str {
        match self {
            Self::Turn(_) => "while a turn is running",
            Self::Compaction { .. } => "while compaction is in progress",
            Self::BranchOp { .. } => "while switching leaf or forking",
            Self::Command { .. } => "while a command is running",
        }
    }

    fn non_turn(kind: ExclusiveOpKind, cancel: CancellationToken) -> Self {
        match kind {
            ExclusiveOpKind::Turn => {
                unreachable!("turns are installed through set_active_turn, not ExclusiveOpGuard")
            }
            ExclusiveOpKind::Compaction => Self::Compaction { cancel },
            ExclusiveOpKind::BranchOp => Self::BranchOp { cancel },
            ExclusiveOpKind::Command => Self::Command { cancel },
        }
    }
}

impl RuntimeState {
    pub(crate) fn exclusive_op_kind(&self) -> Option<ExclusiveOpKind> {
        self.exclusive_op.as_ref().map(SessionExclusiveOp::kind)
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.exclusive_op.is_none()
    }

    pub(crate) fn is_turn_running(&self) -> bool {
        matches!(self.exclusive_op, Some(SessionExclusiveOp::Turn(_)))
    }

    #[cfg(test)]
    pub(crate) fn is_compacting(&self) -> bool {
        matches!(
            self.exclusive_op,
            Some(SessionExclusiveOp::Compaction { .. })
        )
    }

    pub(crate) fn is_non_turn_op_running(&self) -> bool {
        matches!(
            self.exclusive_op,
            Some(
                SessionExclusiveOp::Compaction { .. }
                    | SessionExclusiveOp::BranchOp { .. }
                    | SessionExclusiveOp::Command { .. }
            )
        )
    }

    pub fn active_turn(&self) -> Option<&ActiveTurnState> {
        match self.exclusive_op.as_ref() {
            Some(SessionExclusiveOp::Turn(active)) => Some(active),
            _ => None,
        }
    }

    pub fn active_turn_mut(&mut self) -> Option<&mut ActiveTurnState> {
        match self.exclusive_op.as_mut() {
            Some(SessionExclusiveOp::Turn(active)) => Some(active),
            _ => None,
        }
    }

    pub fn set_active_turn(&mut self, active: ActiveTurnState) {
        debug_assert!(
            self.exclusive_op.is_none(),
            "attempted to start a turn while {:?} is active",
            self.exclusive_op_kind()
        );
        self.exclusive_op = Some(SessionExclusiveOp::Turn(active));
    }

    /// Replaces the currently active turn slot with a promoted follow-up turn.
    /// Never overwrites a non-turn exclusive operation (`Compaction`, `BranchOp`,
    /// or `Command`).
    pub fn replace_active_turn(&mut self, active: ActiveTurnState) {
        debug_assert!(
            !self.is_non_turn_op_running(),
            "attempted to promote a turn while {:?} is active",
            self.exclusive_op_kind()
        );
        self.exclusive_op = Some(SessionExclusiveOp::Turn(active));
    }

    pub fn take_active_turn(&mut self) -> Option<ActiveTurnState> {
        if self.is_turn_running() {
            match self.exclusive_op.take() {
                Some(SessionExclusiveOp::Turn(active)) => Some(active),
                _ => None,
            }
        } else {
            None
        }
    }

    #[cfg(test)]
    pub(crate) fn active_cancel_token(&self) -> Option<CancellationToken> {
        self.exclusive_op.as_ref().map(|op| match op {
            SessionExclusiveOp::Turn(active) => active.cancel.clone(),
            SessionExclusiveOp::Compaction { cancel }
            | SessionExclusiveOp::BranchOp { cancel }
            | SessionExclusiveOp::Command { cancel } => cancel.clone(),
        })
    }

    pub(crate) fn ensure_idle(&self, message: &str) -> Result<(), RpcError> {
        if self.exclusive_op.is_some() {
            return Err(RpcError::invalid_state(message));
        }
        Ok(())
    }

    pub(crate) fn ensure_idle_for(&self, action: &str) -> Result<(), RpcError> {
        if let Some(op) = &self.exclusive_op {
            return Err(RpcError::invalid_state(format!(
                "cannot {action} {}",
                op.busy_phrase()
            )));
        }
        Ok(())
    }

    /// Prompts may queue steering/follow-up input during a running turn, but
    /// must be rejected while any non-turn exclusive operation holds the runtime.
    pub(crate) fn ensure_can_prompt(&self) -> Result<(), RpcError> {
        match &self.exclusive_op {
            None | Some(SessionExclusiveOp::Turn(_)) => Ok(()),
            Some(op) => Err(RpcError::invalid_state(format!(
                "cannot prompt {}",
                op.busy_phrase()
            ))),
        }
    }

    /// Cancels whichever exclusive operation is active and returns whether one
    /// was running. For turns, closes steering and drops queued pre-attach steers.
    pub(crate) fn cancel_exclusive_op(&mut self) -> (bool, bool) {
        match self.exclusive_op.as_mut() {
            Some(SessionExclusiveOp::Turn(active)) => {
                active.accepting_steer = false;
                active.pending_steers.clear();
                active.cancel.cancel();
                (true, self.clear_tracked_steers())
            }
            Some(
                SessionExclusiveOp::Compaction { cancel }
                | SessionExclusiveOp::BranchOp { cancel }
                | SessionExclusiveOp::Command { cancel },
            ) => {
                cancel.cancel();
                (true, false)
            }
            None => (false, false),
        }
    }

    pub(crate) fn begin_non_turn_op(
        &mut self,
        kind: ExclusiveOpKind,
        cancel: CancellationToken,
        busy_message: &str,
    ) -> Result<(), RpcError> {
        self.ensure_idle(busy_message)?;
        self.exclusive_op = Some(SessionExclusiveOp::non_turn(kind, cancel));
        Ok(())
    }

    pub(crate) fn clear_non_turn_op_if_token(&mut self, token: &CancellationToken) -> bool {
        let matches = matches!(
            self.exclusive_op.as_ref(),
            Some(
                SessionExclusiveOp::Compaction { cancel }
                    | SessionExclusiveOp::BranchOp { cancel }
                    | SessionExclusiveOp::Command { cancel }
            ) if cancel.same_token(token)
        );
        if matches {
            self.exclusive_op = None;
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn set_non_turn_op_for_test(
        &mut self,
        kind: ExclusiveOpKind,
        cancel: CancellationToken,
    ) {
        self.exclusive_op = Some(SessionExclusiveOp::non_turn(kind, cancel));
    }

    #[cfg(test)]
    pub(crate) fn clear_exclusive_op_for_test(&mut self) {
        self.exclusive_op = None;
    }
}

/// Clears a non-turn exclusive op slot and either discards queued follow-ups
/// (when killed or cancelled) or promotes the next follow-up (when live and
/// idle), keeping `user_input_pending` synchronized with `state`.
async fn clear_and_promote_locked(
    runtime: Option<&Arc<super::SessionRuntime>>,
    shared: &Arc<super::RuntimeShared>,
    state: &mut RuntimeState,
    token: &CancellationToken,
) {
    let cleared = state.clear_non_turn_op_if_token(token);
    if !cleared {
        return;
    }
    if shared.is_killed() || token.is_cancelled() {
        state.follow_ups.clear();
        if state.clear_tracked_follow_ups() {
            shared.emit_queued_inputs_locked(state).await;
        }
    } else if !shared.is_closed()
        && state.is_idle()
        && !state.follow_ups.is_empty()
        && let Some(runtime) = runtime
    {
        crate::turn::promote_follow_up_locked(runtime, state).await;
    }
    shared.sync_user_input_pending(state);
}

/// RAII owner of a non-turn [`SessionExclusiveOp`] (`Compaction`, `BranchOp`,
/// or `Command`). Clears the slot only if the stored token still matches this
/// guard's token, including on task abort or panic unwind, and promotes queued
/// follow-ups when the session returns to idle.
pub(crate) struct ExclusiveOpGuard {
    shared: Arc<super::RuntimeShared>,
    runtime: Option<Weak<super::SessionRuntime>>,
    pub(crate) token: CancellationToken,
    cleared: bool,
}

impl ExclusiveOpGuard {
    pub(crate) async fn begin(
        runtime: &Arc<super::SessionRuntime>,
        kind: ExclusiveOpKind,
        token: CancellationToken,
        busy_message: &str,
    ) -> Result<Self, RpcError> {
        let mut state = runtime.shared.state.lock().await;
        if runtime.shared.is_deleting() || runtime.shared.is_deleted() {
            return Err(RpcError::session_not_found(&runtime.shared.session_id));
        }
        state.begin_non_turn_op(kind, token.clone(), busy_message)?;
        Ok(Self {
            shared: Arc::clone(&runtime.shared),
            runtime: Some(Arc::downgrade(runtime)),
            token,
            cleared: false,
        })
    }

    pub(crate) fn from_locked(
        runtime: &Arc<super::SessionRuntime>,
        state: &mut RuntimeState,
        kind: ExclusiveOpKind,
        token: CancellationToken,
        busy_message: &str,
    ) -> Result<Self, RpcError> {
        state.begin_non_turn_op(kind, token.clone(), busy_message)?;
        Ok(Self {
            shared: Arc::clone(&runtime.shared),
            runtime: Some(Arc::downgrade(runtime)),
            token,
            cleared: false,
        })
    }

    pub(crate) async fn clear_and_promote(mut self, runtime: &Arc<super::SessionRuntime>) {
        self.cleared = true;
        let mut state = self.shared.state.lock().await;
        clear_and_promote_locked(Some(runtime), &self.shared, &mut state, &self.token).await;
    }
}

impl Drop for ExclusiveOpGuard {
    fn drop(&mut self) {
        if self.cleared {
            return;
        }
        self.cleared = true;
        if let Ok(mut state) = self.shared.state.try_lock() {
            let cleared = state.clear_non_turn_op_if_token(&self.token);
            if cleared && !state.follow_ups.is_empty() {
                if self.shared.is_killed() || self.token.is_cancelled() {
                    state.follow_ups.clear();
                    let had_tracked = state.clear_tracked_follow_ups();
                    self.shared.sync_user_input_pending(&state);
                    if had_tracked && let Ok(handle) = tokio::runtime::Handle::try_current() {
                        let shared = Arc::clone(&self.shared);
                        handle.spawn(async move {
                            let mut state = shared.state.lock().await;
                            shared.emit_queued_inputs_locked(&mut state).await;
                        });
                    }
                } else if !self.shared.is_closed()
                    && state.is_idle()
                    && let Some(runtime) = self.runtime.as_ref().and_then(Weak::upgrade)
                    && let Ok(handle) = tokio::runtime::Handle::try_current()
                {
                    let token = self.token.clone();
                    handle.spawn(async move {
                        let mut state = runtime.shared.state.lock().await;
                        if runtime.shared.is_killed() || token.is_cancelled() {
                            state.follow_ups.clear();
                            if state.clear_tracked_follow_ups() {
                                runtime.shared.emit_queued_inputs_locked(&mut state).await;
                            }
                        } else if !runtime.shared.is_closed()
                            && state.is_idle()
                            && !state.follow_ups.is_empty()
                        {
                            crate::turn::promote_follow_up_locked(&runtime, &mut state).await;
                        }
                        runtime.shared.sync_user_input_pending(&state);
                    });
                }
            } else if cleared {
                self.shared.sync_user_input_pending(&state);
            }
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let shared = Arc::clone(&self.shared);
            let runtime = self.runtime.as_ref().and_then(Weak::upgrade);
            let token = self.token.clone();
            handle.spawn(async move {
                let mut state = shared.state.lock().await;
                clear_and_promote_locked(runtime.as_ref(), &shared, &mut state, &token).await;
            });
        }
    }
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

impl TurnPauseGuard {
    pub(super) fn new(release: oneshot::Sender<()>) -> Self {
        Self {
            release: Some(release),
        }
    }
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

pub(super) fn event_context(event: &SessionEvent) -> Option<&ContextUsage> {
    match event {
        SessionEvent::MessageEnd { context, .. }
        | SessionEvent::TurnEnd { context, .. }
        | SessionEvent::CompactionEnd { context, .. } => context.as_ref(),
        _ => None,
    }
}

/// Evicts the oldest retained durable events so the replay window stays within
/// `max` events.
pub(super) fn trim_journal(state: &mut RuntimeState, max: usize) {
    while state.journal.len() > max {
        state.journal.pop_front();
    }
}
