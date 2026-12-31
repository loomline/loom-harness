use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use loom_core::{InteractionResolution, LoomError, Message};
use loom_protocol::results::{ActiveBackgroundWork, SNAPSHOT_MESSAGE_LIMIT, SnapshotMessage};
use loom_protocol::ui_descriptors::{
    ClientUiCapabilities, UiDescriptor, UiRenderDescriptor, UiResourceDeclaration,
    validate_ui_descriptors, validate_ui_render_descriptors,
};
use loom_protocol::{ActiveTurn, SessionEvent, SessionStatus, Snapshot};
use loom_session::{Session, SessionStore};
use tokio::sync::oneshot;

use crate::extension_ui::{
    ExtensionUiShared, filter_descriptors_for_client, filter_resources_for_client,
};
use crate::ownership::apply_interaction_timeout;

use super::state::{
    PauseRequest, RuntimeState, TurnPauseGuard, notification_messages,
    reconcile_pending_user_messages,
};
use super::{RuntimeShared, SessionRuntime};

pub(crate) type ExtensionAndUiUpdates = (
    Vec<loom_protocol::ExtensionStateSnapshot>,
    Vec<(String, Message)>,
    Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)>,
);

pub(crate) fn drain_extension_and_ui_updates(
    backend: &mut dyn crate::backend::SessionBackend,
) -> ExtensionAndUiUpdates {
    let (extension_updates, content_updates) = match backend.extension_facet_mut() {
        Some(facet) => (
            facet.take_extension_state_updates(),
            facet.take_extension_content_updates(),
        ),
        None => (Vec::new(), Vec::new()),
    };
    let ui_updates = backend
        .ui_facet_mut()
        .and_then(|facet| facet.take_ui_descriptor_updates());
    (extension_updates, content_updates, ui_updates)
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
        Some(TurnPauseGuard::new(release_tx))
    }

    /// Drains any pending backend extension/content/UI updates without
    /// blocking and emits them while the caller holds `state`. Used before
    /// subscribing a new client and taking a snapshot so live subscribers
    /// still receive queued updates and the snapshot covers them atomically.
    /// When the backend lock is busy, still drains extension content updates
    /// via any lock-free drainer exposed by the backend.
    pub async fn flush_backend_updates_locked(&self, state: &mut RuntimeState) -> bool {
        let updates = match self.backend.try_lock() {
            Ok(mut backend) => {
                let (extension_updates, content_updates, ui_updates) =
                    drain_extension_and_ui_updates(backend.as_mut());
                (
                    extension_updates,
                    content_updates,
                    ui_updates,
                    backend.take_context_events(),
                    Some(backend.diagnostics()),
                )
            }
            Err(_) => {
                if let Some(drainer) = self.shared.extension_content_drainer() {
                    let content_updates = drainer();
                    emit_extension_content_updates_locked(&self.shared, state, content_updates)
                        .await;
                }
                if let Some(drainer) = self.shared.context_event_drainer() {
                    for event in drainer() {
                        self.shared.emit_locked(state, event).await;
                    }
                }
                return false;
            }
        };
        let (extension_updates, content_updates, ui_updates, context_events, diagnostics) = updates;
        emit_extension_state_updates_locked(&self.shared, state, extension_updates).await;
        emit_extension_content_updates_locked(&self.shared, state, content_updates).await;
        emit_ui_descriptor_updates_locked(
            &self.shared,
            state,
            self.extension_ui.as_ref(),
            ui_updates,
        )
        .await;
        for event in context_events {
            self.shared.emit_locked(state, event).await;
        }
        if let Some(diagnostics) = diagnostics {
            emit_diagnostics_if_changed_locked(&self.shared, state, diagnostics).await;
        }
        true
    }

    /// Builds a snapshot from the locked runtime state; callers hold the state
    /// lock so the snapshot is consistent with journal/seq.
    ///
    /// Persisted extension content IDs are intentionally NOT seeded into
    /// `seen_extension_content_ids` here: `emit_extension_content_updates_locked`
    /// already records every drained ID before emitting, so seeding from
    /// `store.load()` could only suppress entries persisted concurrently
    /// between drain and load before existing subscribers received them live.
    pub fn snapshot_locked(&self, state: &mut RuntimeState) -> Result<Snapshot, LoomError> {
        let capabilities = self
            .extension_ui
            .as_ref()
            .map(|ui| ui.capabilities())
            .unwrap_or_else(ClientUiCapabilities::none);
        self.snapshot_locked_for_client(state, &capabilities)
    }

    pub fn snapshot_locked_for_client(
        &self,
        state: &mut RuntimeState,
        capabilities: &ClientUiCapabilities,
    ) -> Result<Snapshot, LoomError> {
        let session = self.shared.store.load(&self.shared.session_id)?;
        let mut entries = session.project_client_entries()?;
        crate::translate::sanitize_projected_messages(&mut entries);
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
        // Bound persisted transcript messages by count and serialized byte
        // budget (with wire preview truncation) so snapshots fit comfortably
        // under the frame limit; older pages are fetched through
        // `session/history` using `history_cursor`.
        state.pending_user_messages = pending.clone();
        let previewed_pending: Vec<SnapshotMessage> = pending
            .into_iter()
            .map(|mut entry| {
                entry.message.content = crate::translate::preview_blocks(
                    &entry.message.content,
                    entry.message.role == loom_core::Role::Tool,
                );
                SnapshotMessage {
                    entry_id: None,
                    message: entry.message,
                }
            })
            .collect();
        let pending_bytes: usize = previewed_pending
            .iter()
            .map(|item| crate::translate::json_serialized_len(item).saturating_add(1))
            .sum();
        let entries_budget = TRANSCRIPT_PAGE_BYTE_BUDGET.saturating_sub(pending_bytes);
        let (mut messages, history_cursor) =
            preview_and_bound_messages(entries, SNAPSHOT_MESSAGE_LIMIT, entries_budget);
        messages.extend(previewed_pending);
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
        let pending_extension_ui = if capabilities.supports_interactive_modal() {
            self.extension_ui
                .as_ref()
                .map(|ui| ui.pending_prompts(&self.shared.session_id))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let (ui_descriptors, ui_render_descriptors) = filter_descriptors_for_client(
            capabilities,
            state.ui_descriptors.clone(),
            state.ui_render_descriptors.clone(),
        );
        let ui_resources = merged_ui_resources_for_client(
            state,
            self.extension_ui.as_ref(),
            &self.shared.session_id,
            capabilities,
        );
        let tasks = self
            .shared
            .task_control()
            .map(|control| control.list_tasks())
            .unwrap_or_default();
        let (background_tasks, subagents) = match self.backend.try_lock() {
            Ok(backend) => {
                self.shared.sync_from_backend(backend.as_ref());
                let work = backend.active_work();
                self.shared.set_cached_active_work(work.0, work.1);
                work
            }
            Err(_) => {
                let (cached_tasks, cached_subagents) = self.shared.cached_active_work();
                let live_tasks = if self.shared.task_control().is_some() {
                    tasks
                        .iter()
                        .filter(|task| crate::is_active_task_state(&task.state))
                        .count()
                } else {
                    cached_tasks
                };
                (live_tasks, cached_subagents)
            }
        };
        state.active_work = (background_tasks, subagents);
        let is_killed = self.shared.is_killed();
        let pause_reason = self.shared.pause_reason();
        let subsession = self.shared.subsession_descriptor();
        let subsessions = self.shared.child_subsession_descriptors();
        let status = if is_killed {
            SessionStatus::Killed
        } else if state.active.is_some() {
            SessionStatus::Running
        } else if pause_reason.is_some() {
            SessionStatus::Paused
        } else {
            SessionStatus::Idle
        };
        let resumable = is_resumable_state(
            status,
            subsession.as_ref(),
            has_abandoned_invocation(&session),
        );
        let mut info = state.info.clone();
        info.name = super::state::latest_session_name(&session);
        info.last_error = latest_invocation_error(&session);
        state.reconcile_queued_steers();
        let queued_inputs = state.queued_input_items();
        Ok(Snapshot {
            session_id: self.shared.session_id.clone(),
            log_epoch: state.log_epoch,
            seq: state.seq,
            commit_seq: session.commit_seq,
            writer_epoch: session.writer_epoch,
            branch_id: Some(session.branch_id.clone()),
            head: session.leaf.clone(),
            status,
            pause_reason,
            resumable,
            subsession,
            subsessions,
            active_turn: state.active.as_ref().map(|active| ActiveTurn {
                turn_id: active.turn_id.clone(),
                index: active.index.load(Ordering::SeqCst),
            }),
            active_work: Some(ActiveBackgroundWork {
                background_tasks,
                subagents,
            }),
            tasks,
            info,
            messages,
            history_cursor,
            pending_interactions,
            pending_ui_prompt_count: self.shared.pending_ui_prompt_count(),
            pending_extension_ui,
            usage: state.usage.clone(),
            extension_states,
            ui_descriptors,
            ui_render_descriptors,
            ui_resources,
            themes: state.themes.clone(),
            queued_inputs,
            diagnostics: state.diagnostics.clone(),
        })
    }
}

/// Safe aggregate serialized byte cap for projected message lists in
/// `Snapshot.messages` and `SessionHistoryResult.messages`. Sized at half of
/// `DEFAULT_MAX_FRAME_BYTES` (2 MiB) so envelope metadata, interactions, UI
/// descriptors, and pending messages stay comfortably under the 4 MiB wire limit.
pub(crate) const TRANSCRIPT_PAGE_BYTE_BUDGET: usize = loom_protocol::DEFAULT_MAX_FRAME_BYTES / 2;

/// Derives the transcript page byte budget from a configured frame limit,
/// never exceeding [`TRANSCRIPT_PAGE_BYTE_BUDGET`].
pub(crate) fn transcript_byte_budget(max_frame_bytes: usize) -> usize {
    (max_frame_bytes / 2).min(TRANSCRIPT_PAGE_BYTE_BUDGET)
}

/// Applies wire preview truncation (`preview_blocks`) to the newest messages
/// within `count_limit` and `byte_budget`, keeping at least the newest message
/// even if it exceeds `byte_budget` after preview truncation. Returns the
/// selected messages in chronological order plus the cursor (`entry_id` of the
/// oldest included message) when older entries were omitted.
pub(crate) fn preview_and_bound_messages(
    entries: Vec<(Option<String>, Message)>,
    count_limit: usize,
    byte_budget: usize,
) -> (Vec<SnapshotMessage>, Option<String>) {
    let total = entries.len();
    let mut kept = Vec::new();
    let mut used_bytes = 0usize;
    for (entry_id, mut message) in entries.into_iter().rev() {
        if kept.len() >= count_limit {
            break;
        }
        message.content = crate::translate::preview_blocks(
            &message.content,
            message.role == loom_core::Role::Tool,
        );
        let item = SnapshotMessage { entry_id, message };
        let item_bytes = crate::translate::json_serialized_len(&item).saturating_add(1);
        if !kept.is_empty() && used_bytes.saturating_add(item_bytes) > byte_budget {
            break;
        }
        used_bytes = used_bytes.saturating_add(item_bytes);
        kept.push(item);
    }
    kept.reverse();
    let cursor = if total > kept.len() {
        kept.first().and_then(|item| item.entry_id.clone())
    } else {
        None
    };
    (kept, cursor)
}

/// Returns the sanitized [`loom_core::FailureRecord`] from the most recent
/// `InvocationEnded` entry on the active branch, or `None` when the latest
/// invocation succeeded, carried no error, or was marked `AuditOnly`.
pub(crate) fn latest_invocation_error(session: &Session) -> Option<loom_core::FailureRecord> {
    let path = session.current_path().ok()?;
    for entry in path.into_iter().rev() {
        if let loom_session::EntryKind::InvocationEnded { error, .. } = &entry.kind {
            return error
                .as_ref()
                .and_then(crate::translate::sanitize_failure_record);
        }
    }
    None
}

/// Returns `true` when the active branch carries an unclosed
/// `InvocationStarted` entry with no matching `InvocationEnded`.
pub(crate) fn has_abandoned_invocation(session: &Session) -> bool {
    let Ok(path) = session.current_path() else {
        return false;
    };
    let mut open = std::collections::BTreeSet::new();
    for entry in path {
        match &entry.kind {
            loom_session::EntryKind::InvocationStarted { execution, .. } => {
                open.insert(execution.invocation_id.as_str());
            }
            loom_session::EntryKind::InvocationEnded { execution, .. } => {
                open.remove(execution.invocation_id.as_str());
            }
            _ => {}
        }
    }
    !open.is_empty()
}

/// Computes whether a snapshot can be resumed via `session/continue`.
pub(crate) fn is_resumable_state(
    status: SessionStatus,
    subsession: Option<&loom_protocol::subsession::SubsessionDescriptor>,
    abandoned_invocation: bool,
) -> bool {
    if matches!(status, SessionStatus::Killed | SessionStatus::Running) {
        return false;
    }
    if status == SessionStatus::Paused {
        return true;
    }
    if subsession.is_some_and(|desc| {
        matches!(
            desc.state,
            loom_protocol::subsession::SubsessionState::Paused
                | loom_protocol::subsession::SubsessionState::Failed
                | loom_protocol::subsession::SubsessionState::TimedOut
                | loom_protocol::subsession::SubsessionState::Interrupted
        )
    }) {
        return true;
    }
    abandoned_invocation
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

/// Emits client-visible extension content updates (`user_only` / `both`) as
/// durable `message_start`/`message_end` pairs while the caller holds the
/// runtime state lock. Entries are already persisted in the session store, so
/// they are not tracked in `pending_user_messages`.
pub(crate) async fn emit_extension_content_updates_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    updates: Vec<(String, Message)>,
) {
    if updates.is_empty() || shared.is_deleted() || shared.is_deleting() {
        return;
    }
    let turn_id = state
        .active
        .as_ref()
        .map(|active| active.turn_id.clone())
        .unwrap_or_default();
    for (message_id, mut message) in updates {
        if state.seen_extension_content_ids.contains(&message_id) {
            continue;
        }
        state.seen_extension_content_ids.insert(message_id.clone());
        message.content = crate::translate::preview_blocks(&message.content, false);
        shared
            .emit_locked(
                state,
                SessionEvent::MessageStart {
                    message_id: message_id.clone(),
                    role: message.role,
                    turn_id: turn_id.clone(),
                },
            )
            .await;
        shared
            .emit_locked(
                state,
                SessionEvent::MessageEnd {
                    message_id,
                    message,
                    context: None,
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
    merged_ui_resources_for_client(state, extension_ui, session_id, &capabilities)
}

pub(crate) fn merged_ui_resources_for_client(
    state: &RuntimeState,
    extension_ui: Option<&Arc<ExtensionUiShared>>,
    session_id: &str,
    capabilities: &ClientUiCapabilities,
) -> Vec<UiResourceDeclaration> {
    if !capabilities.supports_resources() {
        return Vec::new();
    }
    let mut ui_resources = state.ui_resources.clone();
    if let Some(extension_ui) = extension_ui {
        ui_resources.extend(extension_ui.ui_resources(session_id));
    }
    ui_resources.sort_by(|left, right| left.uri.cmp(&right.uri));
    ui_resources.dedup_by(|left, right| left.uri == right.uri);
    filter_resources_for_client(capabilities, ui_resources)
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

/// Replaces `state.themes` and emits `themes_changed` only when the
/// advertised theme list changed. Callers hold the runtime state lock.
pub(crate) async fn emit_themes_if_changed_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    themes: Vec<loom_protocol::results::ThemeDescriptor>,
) {
    if state.themes == themes {
        return;
    }
    state.themes = themes.clone();
    if !shared.is_deleted() && !shared.is_deleting() {
        shared
            .emit_locked(state, SessionEvent::ThemesChanged { themes })
            .await;
    }
}

/// Replaces `state.diagnostics` and emits transient `diagnostic` events for
/// each newly added or changed diagnostic. Callers hold the runtime state lock.
pub(crate) async fn emit_diagnostics_if_changed_locked(
    shared: &Arc<RuntimeShared>,
    state: &mut RuntimeState,
    diagnostics: Vec<loom_protocol::DiagnosticEntry>,
) {
    if state.diagnostics == diagnostics {
        return;
    }
    let prev = std::mem::replace(&mut state.diagnostics, diagnostics.clone());
    if !shared.is_deleted() && !shared.is_deleting() {
        for diagnostic in diagnostics {
            if !prev.contains(&diagnostic) {
                shared
                    .emit_locked(state, SessionEvent::Diagnostic { diagnostic })
                    .await;
            }
        }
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
    let durable_ids: std::collections::BTreeSet<String> =
        loom_session::pending_suspensions(&session)?
            .into_iter()
            .map(|(_, req)| req.interaction_id().to_string())
            .collect();
    let pending = loom_session::pending_ephemeral_interactions(&session)?;
    let mut resolved = 0;
    for interaction in pending {
        if durable_ids.contains(&interaction.id) {
            continue;
        }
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
    use loom_core::{
        ErrorDisposition, ErrorKind, ErrorPhase, ErrorVisibility, ExecutionRef, FailureOrigin,
        FailureRecord, SideEffectState,
    };
    use loom_session::{EntryKind, FileSessionStore, InvocationEndStatus};

    use super::*;

    fn exec_ref(session_id: &str, invocation_id: &str) -> ExecutionRef {
        ExecutionRef {
            session_id: session_id.into(),
            agent_id: "test".into(),
            invocation_id: invocation_id.into(),
            branch_id: None,
            operation_id: None,
            parent_operation_id: None,
        }
    }

    #[test]
    fn latest_invocation_error_redacts_omits_audit_only_and_clears_on_success() {
        let dir = std::env::temp_dir().join(format!("loom-snap-err-{}", uuid::Uuid::new_v4()));
        let store = FileSessionStore::new(&dir);
        let session = store.create().unwrap();
        let secret = "sk-proj-1234567890abcdefghijklmnopqrstuvwxyz";
        let record = FailureRecord {
            origin: FailureOrigin::Provider,
            kind: ErrorKind::Auth,
            phase: Some(ErrorPhase::Transport),
            retryable: false,
            disposition: ErrorDisposition::AskUser,
            side_effect: SideEffectState::NotStarted,
            visibility: ErrorVisibility::Both,
            code: None,
            provider_code: None,
            http_status: Some(401),
            retry_after_ms: None,
            request_id: Some("req-1".into()),
            attempts: 1,
            message: format!("invalid key {secret}"),
            hint: Some(format!("rotate {secret}")),
            source: None,
        };
        store
            .append(
                &session.id,
                EntryKind::InvocationEnded {
                    execution: exec_ref(&session.id, "inv-1"),
                    status: InvocationEndStatus::Error,
                    error: Some(record.clone()),
                },
            )
            .unwrap();
        let loaded = store.load(&session.id).unwrap();
        let err = latest_invocation_error(&loaded).expect("sanitized failure record");
        assert!(!err.message.contains(secret));
        assert!(!err.hint.as_deref().unwrap_or_default().contains(secret));

        // AuditOnly errors must not appear in client-facing SessionInfo.
        let mut audit = record;
        audit.visibility = ErrorVisibility::AuditOnly;
        store
            .append(
                &session.id,
                EntryKind::InvocationEnded {
                    execution: exec_ref(&session.id, "inv-2"),
                    status: InvocationEndStatus::Error,
                    error: Some(audit),
                },
            )
            .unwrap();
        let loaded = store.load(&session.id).unwrap();
        assert_eq!(latest_invocation_error(&loaded), None);

        // Subsequent succeeding invocation clears last_error.
        store
            .append(
                &session.id,
                EntryKind::InvocationEnded {
                    execution: exec_ref(&session.id, "inv-3"),
                    status: InvocationEndStatus::Completed,
                    error: None,
                },
            )
            .unwrap();
        let loaded = store.load(&session.id).unwrap();
        assert_eq!(latest_invocation_error(&loaded), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
