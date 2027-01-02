//! Extension custom UI lifecycle, pending request tracking, and form state.

use std::collections::BTreeMap;

use loom_app_client::{
    ClientError, ExtensionUiAction, ExtensionUiCloseParams, ExtensionUiResolveResult,
    ExtensionUiShowParams, ExtensionUiUpdateParams, UiDocument, UiListItem, UiNode,
    validate_ui_document,
};
use serde_json::Value as JsonValue;

use crate::editor::Composer;
use crate::transcript::NoticeLevel;
use crate::width::{sanitize_text, truncate_with_ellipsis};

use super::effects::Effect;
use super::modals::Modal;
use super::state::AppState;

/// Upper bound on notification prompt text derived from a document.
const PROMPT_WIDTH: usize = 120;

/// Pending request metadata tracked outside the modal stack so notifications
/// and session switches can act on requests even when covered by another modal.
#[derive(Debug, Clone)]
pub(crate) struct PendingExtensionUi {
    pub(crate) session_id: String,
    pub(crate) prompt: String,
    pub(crate) params: ExtensionUiShowParams,
    pub(crate) cancelling: bool,
}

/// Interactive state for one id-bearing node in a UI document.
#[derive(Debug, Clone)]
pub enum ExtensionUiControlState {
    /// Select control with the current option index.
    Select {
        /// Node id used as the response key.
        id: String,
        /// Options from the latest document.
        options: Vec<String>,
        /// Selected option index.
        selected: usize,
    },
    /// Multi-select control returning a bounded string array.
    MultiSelect {
        /// Node id used as the response key.
        id: String,
        /// Options from the latest document.
        options: Vec<String>,
        /// Selected option indices (sorted unique).
        selected: Vec<usize>,
        /// Highlighted option cursor index.
        cursor: usize,
    },
    /// Confirm control with its current boolean value.
    Confirm {
        /// Node id used as the response key.
        id: String,
        /// Current boolean value.
        value: bool,
    },
    /// Text input control backed by the shared composer editor.
    Input {
        /// Node id used as the response key.
        id: String,
        /// Shared editor state for the field.
        composer: Composer,
        /// Whether the value must be masked when rendered.
        secret: bool,
        /// Whether a secret input is temporarily revealed by the user (`Alt+R`).
        revealed: bool,
        /// Whether newline insertion is allowed.
        multiline: bool,
    },
}

impl ExtensionUiControlState {
    /// Stable node id for this control.
    pub fn id(&self) -> &str {
        match self {
            Self::Select { id, .. }
            | Self::MultiSelect { id, .. }
            | Self::Confirm { id, .. }
            | Self::Input { id, .. } => id,
        }
    }

    /// Response value for this control (scalar or string array for `MultiSelect`).
    pub fn value(&self) -> JsonValue {
        match self {
            Self::Select {
                options, selected, ..
            } => JsonValue::String(options.get(*selected).cloned().unwrap_or_else(String::new)),
            Self::MultiSelect {
                options, selected, ..
            } => {
                let mut indices = selected.clone();
                indices.sort_unstable();
                indices.dedup();
                JsonValue::Array(
                    indices
                        .into_iter()
                        .filter_map(|index| options.get(index).cloned().map(JsonValue::String))
                        .collect(),
                )
            }
            Self::Confirm { value, .. } => JsonValue::Bool(*value),
            Self::Input { composer, .. } => JsonValue::String(composer.expanded_text()),
        }
    }
}

/// Extract controls in document order with defaults from the nodes.
pub fn controls_from_document(document: &UiDocument) -> Vec<ExtensionUiControlState> {
    let mut controls = Vec::new();
    collect_controls(&document.body, &mut controls);
    controls
}

fn collect_controls(nodes: &[UiNode], controls: &mut Vec<ExtensionUiControlState>) {
    for node in nodes {
        match node {
            UiNode::Select {
                id,
                options,
                default,
                ..
            } => {
                let selected = default
                    .as_deref()
                    .and_then(|value| options.iter().position(|option| option == value))
                    .unwrap_or(0);
                controls.push(ExtensionUiControlState::Select {
                    id: id.clone(),
                    options: options.clone(),
                    selected,
                });
            }
            UiNode::MultiSelect {
                id,
                options,
                default,
                ..
            } => {
                let mut selected: Vec<usize> = default
                    .iter()
                    .filter_map(|value| options.iter().position(|option| option == value))
                    .collect();
                selected.sort_unstable();
                selected.dedup();
                controls.push(ExtensionUiControlState::MultiSelect {
                    id: id.clone(),
                    options: options.clone(),
                    selected,
                    cursor: 0,
                });
            }
            UiNode::Confirm { id, default, .. } => {
                controls.push(ExtensionUiControlState::Confirm {
                    id: id.clone(),
                    value: default.unwrap_or(false),
                });
            }
            UiNode::Input {
                id,
                default,
                secret,
                multiline,
                ..
            } => {
                let mut composer = Composer::new();
                if let Some(default) = default {
                    composer.set_text(default);
                }
                controls.push(ExtensionUiControlState::Input {
                    id: id.clone(),
                    composer,
                    secret: *secret,
                    revealed: false,
                    multiline: *multiline,
                });
            }
            UiNode::Row { children } => collect_controls(children, controls),
            UiNode::Form { fields, .. } => collect_controls(fields, controls),
            UiNode::Text { .. }
            | UiNode::Markdown { .. }
            | UiNode::Code { .. }
            | UiNode::Diff { .. }
            | UiNode::List { .. }
            | UiNode::Progress { .. } => {}
        }
    }
}

/// Replace a modal's document while preserving matching control values and focus.
pub(crate) fn replace_extension_ui_document(modal: &mut Modal, new_document: UiDocument) {
    let Modal::ExtensionUi {
        document,
        controls,
        focus,
        selected_action,
        follow_focus,
        ..
    } = modal
    else {
        return;
    };
    let old_action_id = document
        .actions
        .get(*selected_action)
        .map(|action| action.id.clone());
    let old_focus_was_actions = !document.actions.is_empty() && *focus == controls.len();
    let old_focus = controls.get(*focus).map(|control| control.id().to_string());
    let old_controls = std::mem::take(controls);
    let mut next = controls_from_document(&new_document);
    for control in &mut next {
        let Some(previous) = old_controls
            .iter()
            .find(|previous| previous.id() == control.id())
        else {
            continue;
        };
        match (control, previous) {
            (
                ExtensionUiControlState::Select {
                    options, selected, ..
                },
                ExtensionUiControlState::Select {
                    options: previous_options,
                    selected: previous_selected,
                    ..
                },
            ) => {
                if let Some(value) = previous_options.get(*previous_selected)
                    && let Some(index) = options.iter().position(|option| option == value)
                {
                    *selected = index;
                }
            }
            (
                ExtensionUiControlState::MultiSelect {
                    options,
                    selected,
                    cursor,
                    ..
                },
                ExtensionUiControlState::MultiSelect {
                    options: previous_options,
                    selected: previous_selected,
                    cursor: previous_cursor,
                    ..
                },
            ) => {
                let mut next_selected: Vec<usize> = previous_selected
                    .iter()
                    .filter_map(|&idx| previous_options.get(idx))
                    .filter_map(|value| options.iter().position(|option| option == value))
                    .collect();
                next_selected.sort_unstable();
                next_selected.dedup();
                *selected = next_selected;
                *cursor = if options.is_empty() {
                    0
                } else {
                    (*previous_cursor).min(options.len() - 1)
                };
            }
            (
                ExtensionUiControlState::Confirm { value, .. },
                ExtensionUiControlState::Confirm {
                    value: previous_value,
                    ..
                },
            ) => {
                *value = *previous_value;
            }
            (
                ExtensionUiControlState::Input {
                    composer, revealed, ..
                },
                ExtensionUiControlState::Input {
                    composer: previous_composer,
                    revealed: previous_revealed,
                    ..
                },
            ) => {
                *composer = previous_composer.clone();
                *revealed = *previous_revealed;
            }
            _ => {}
        }
    }
    let next_focus = if old_focus_was_actions && !new_document.actions.is_empty() {
        Some(next.len())
    } else {
        old_focus
            .as_deref()
            .and_then(|id| next.iter().position(|control| control.id() == id))
    };
    if next_focus != Some(*focus) {
        *follow_focus = true;
    }
    *focus = next_focus.unwrap_or(0);
    *selected_action = old_action_id
        .as_deref()
        .and_then(|id| new_document.actions.iter().position(|a| a.id == id))
        .unwrap_or(0);
    *controls = next;
    *document = new_document;
}

/// Build the scalar values map submitted for the current controls.
pub fn extension_ui_values(controls: &[ExtensionUiControlState]) -> BTreeMap<String, JsonValue> {
    controls
        .iter()
        .map(|control| (control.id().to_string(), control.value()))
        .collect()
}

/// Derive a notification prompt from the document title, first text, or label.
pub fn extension_ui_prompt(document: &UiDocument) -> String {
    let candidate = document
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .or_else(|| first_text(&document.body))
        .or_else(|| first_label(&document.body))
        .unwrap_or("extension UI");
    let cleaned = sanitize_text(candidate).replace('\n', " ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "extension UI".to_string()
    } else {
        truncate_with_ellipsis(trimmed, PROMPT_WIDTH)
    }
}

fn first_text(nodes: &[UiNode]) -> Option<&str> {
    for node in nodes {
        match node {
            UiNode::Text { text, .. } | UiNode::Markdown { text } => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed);
                }
            }
            UiNode::Row { children } => {
                if let Some(text) = first_text(children) {
                    return Some(text);
                }
            }
            UiNode::Form { fields, .. } => {
                if let Some(text) = first_text(fields) {
                    return Some(text);
                }
            }
            UiNode::Select { .. }
            | UiNode::MultiSelect { .. }
            | UiNode::Confirm { .. }
            | UiNode::Input { .. }
            | UiNode::Code { .. }
            | UiNode::Diff { .. }
            | UiNode::List { .. }
            | UiNode::Progress { .. } => {}
        }
    }
    None
}

fn non_empty_label(label: &str) -> Option<&str> {
    let trimmed = label.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn first_label(nodes: &[UiNode]) -> Option<&str> {
    for node in nodes {
        match node {
            UiNode::Text { .. } | UiNode::Markdown { .. } => {}
            UiNode::Code { language, .. } => {
                if let Some(language) = language.as_deref().and_then(non_empty_label) {
                    return Some(language);
                }
            }
            UiNode::Diff { path, .. } => {
                if let Some(path) = path.as_deref().and_then(non_empty_label) {
                    return Some(path);
                }
            }
            UiNode::Row { children } => {
                if let Some(label) = first_label(children) {
                    return Some(label);
                }
            }
            UiNode::Select { label, .. }
            | UiNode::MultiSelect { label, .. }
            | UiNode::Confirm { label, .. }
            | UiNode::Input { label, .. } => {
                if let Some(label) = non_empty_label(label) {
                    return Some(label);
                }
            }
            UiNode::Form {
                fields,
                submit_label,
            } => {
                if let Some(label) = first_label(fields) {
                    return Some(label);
                }
                if let Some(label) = submit_label.as_deref().and_then(non_empty_label) {
                    return Some(label);
                }
            }
            UiNode::List { items } => {
                if let Some(label) = first_list_label(items) {
                    return Some(label);
                }
            }
            UiNode::Progress { label, .. } => {
                if let Some(label) = label.as_deref().and_then(non_empty_label) {
                    return Some(label);
                }
            }
        }
    }
    None
}

fn first_list_label(items: &[UiListItem]) -> Option<&str> {
    items.iter().find_map(|item| non_empty_label(&item.label))
}

impl AppState {
    pub(crate) fn apply_extension_ui_show(&mut self, params: ExtensionUiShowParams) -> Vec<Effect> {
        if params.session_id != self.session_id || params.request_id.is_empty() {
            return Vec::new();
        }
        if validate_ui_document(&params.document).is_err() {
            return Vec::new();
        }
        let prompt = extension_ui_prompt(&params.document);
        if self.pending_extension_ui.contains_key(&params.request_id) {
            let current = self.session_id.clone();
            if let Some(modal) = self.modals.extension_ui_mut(&params.request_id)
                && let Modal::ExtensionUi { session_id, .. } = &*modal
                && *session_id == current
            {
                replace_extension_ui_document(modal, params.document.clone());
            }
            if let Some(pending) = self.pending_extension_ui.get_mut(&params.request_id) {
                pending.prompt = prompt;
                pending.params.document = params.document;
            }
            return Vec::new();
        }
        let controls = controls_from_document(&params.document);
        let request_id = params.request_id.clone();
        self.modals.push(Modal::ExtensionUi {
            request_id: request_id.clone(),
            session_id: params.session_id.clone(),
            extension: params.extension.clone(),
            generation: params.generation,
            document: params.document.clone(),
            controls,
            focus: 0,
            selected_action: 0,
            scroll: 0,
            follow_focus: true,
            submitting: false,
            error: None,
        });
        self.pending_extension_ui.insert(
            request_id.clone(),
            PendingExtensionUi {
                session_id: params.session_id.clone(),
                prompt: prompt.clone(),
                params,
                cancelling: false,
            },
        );
        self.notify_extension_ui_wait(request_id, prompt);
        self.reset_file_search()
    }

    pub(crate) fn apply_extension_ui_update(
        &mut self,
        params: ExtensionUiUpdateParams,
    ) -> Vec<Effect> {
        let current = self.session_id.clone();
        let Some(pending) = self.pending_extension_ui.get(&params.request_id) else {
            return Vec::new();
        };
        if pending.session_id != current {
            return Vec::new();
        }
        if validate_ui_document(&params.document).is_err() {
            return Vec::new();
        }
        let prompt = extension_ui_prompt(&params.document);
        if let Some(modal) = self.modals.extension_ui_mut(&params.request_id) {
            if let Modal::ExtensionUi { session_id, .. } = &*modal
                && *session_id != current
            {
                return Vec::new();
            }
            replace_extension_ui_document(modal, params.document.clone());
        }
        // Always update pending metadata even when the modal is temporarily
        // absent (for example while a ModalCancel RPC is in flight), so a
        // failed cancel reopens with the latest document.
        if let Some(pending) = self.pending_extension_ui.get_mut(&params.request_id) {
            pending.prompt = prompt;
            pending.params.document = params.document;
        }
        Vec::new()
    }

    pub(crate) fn apply_extension_ui_close(&mut self, params: ExtensionUiCloseParams) {
        let current = self.session_id.clone();
        let Some(pending) = self.pending_extension_ui.get(&params.request_id) else {
            return;
        };
        if pending.session_id != current {
            return;
        }
        self.pending_extension_ui.remove(&params.request_id);
        self.modals.remove_extension_ui(&params.request_id);
    }

    pub(crate) fn apply_extension_ui_resolved(
        &mut self,
        session_id: String,
        request_id: String,
        result: Result<ExtensionUiResolveResult, ClientError>,
    ) {
        if session_id != self.session_id {
            return;
        }
        let tracked = self
            .pending_extension_ui
            .get(&request_id)
            .filter(|pending| pending.session_id == session_id)
            .map(|pending| pending.cancelling);
        match result {
            Ok(resolved) => {
                let Some(was_cancelling) = tracked else {
                    return;
                };
                self.pending_extension_ui.remove(&request_id);
                self.modals.remove_extension_ui(&request_id);
                if !resolved.resolved && !was_cancelling {
                    let message = "extension UI request is no longer active";
                    self.transcript.push_notice(message, NoticeLevel::Warning);
                    self.status_hint = Some(message.to_string());
                }
            }
            Err(error) => {
                self.report_error("resolve extension UI", &error);
                if tracked.is_none() {
                    return;
                }
                if let Some(pending) = self.pending_extension_ui.get_mut(&request_id) {
                    pending.cancelling = false;
                }
                if let Some(Modal::ExtensionUi {
                    session_id: modal_session,
                    submitting,
                    error: modal_error,
                    ..
                }) = self.modals.extension_ui_mut(&request_id)
                    && *modal_session == session_id
                {
                    *submitting = false;
                    *modal_error = Some(error.to_string());
                } else if let Some(pending) = self.pending_extension_ui.get(&request_id).cloned()
                    && pending.session_id == session_id
                {
                    let params = pending.params;
                    let controls = controls_from_document(&params.document);
                    self.modals.push(Modal::ExtensionUi {
                        request_id: params.request_id,
                        session_id: params.session_id,
                        extension: params.extension,
                        generation: params.generation,
                        document: params.document,
                        controls,
                        focus: 0,
                        selected_action: 0,
                        scroll: 0,
                        follow_focus: true,
                        submitting: false,
                        error: Some(error.to_string()),
                    });
                }
            }
        }
    }

    pub(crate) fn cancel_pending_extension_ui(&mut self, session_id: &str) -> Vec<Effect> {
        let ids: Vec<String> = self
            .pending_extension_ui
            .iter()
            .filter(|(_, pending)| pending.session_id == session_id)
            .map(|(request_id, _)| request_id.clone())
            .collect();
        let mut effects = Vec::new();
        for request_id in ids {
            let Some(pending) = self.pending_extension_ui.remove(&request_id) else {
                continue;
            };
            self.modals.remove_extension_ui(&request_id);
            effects.push(Effect::ExtensionUiResolve {
                session_id: pending.session_id,
                request_id,
                action: ExtensionUiAction::Cancelled,
                action_id: None,
                values: BTreeMap::new(),
            });
        }
        effects
    }

    pub(crate) fn notify_pending_extension_ui(&mut self) {
        let pending: Vec<(String, String)> = self
            .pending_extension_ui
            .iter()
            .map(|(request_id, pending)| (request_id.clone(), pending.prompt.clone()))
            .collect();
        for (request_id, prompt) in pending {
            self.notify_extension_ui_wait(request_id, prompt);
        }
    }

    /// Reconciles local pending extension UI modals against an authoritative
    /// snapshot (removing vanished requests, refreshing updated documents, and
    /// opening newly arrived ones).
    pub(crate) fn reconcile_pending_extension_ui(
        &mut self,
        pending_ui: &[ExtensionUiShowParams],
    ) -> Vec<Effect> {
        let snapshot_ids: std::collections::BTreeSet<&str> = pending_ui
            .iter()
            .map(|pending| pending.request_id.as_str())
            .collect();
        let vanished_ids: Vec<String> = self
            .pending_extension_ui
            .iter()
            .filter(|(id, pending)| {
                pending.session_id == self.session_id && !snapshot_ids.contains(id.as_str())
            })
            .map(|(id, _)| id.clone())
            .collect();
        for request_id in vanished_ids {
            self.pending_extension_ui.remove(&request_id);
            self.modals.remove_extension_ui(&request_id);
        }
        let mut effects = Vec::new();
        for pending in pending_ui {
            effects.extend(self.apply_extension_ui_show(pending.clone()));
        }
        effects
    }

    pub(crate) fn cleanup_closed_modal(&mut self, modal: &Modal) {
        if let Modal::ExtensionUi { request_id, .. } = modal {
            self.pending_extension_ui.remove(request_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{OpenedSession, RpcOutcome};
    use loom_app_client::{
        ServerCapabilities, SessionInfo, SessionLoadResult, SessionStatus, Snapshot,
    };

    fn pending_ui(session_id: &str, request_id: &str, title: &str) -> ExtensionUiShowParams {
        ExtensionUiShowParams {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
            extension: "ext-test".to_string(),
            generation: 1,
            document: UiDocument {
                title: Some(title.to_string()),
                body: vec![UiNode::Text {
                    text: "Pick one".to_string(),
                    link: None,
                }],
                actions: Vec::new(),
            },
        }
    }

    fn snapshot_with_pending_ui(
        session_id: &str,
        seq: u64,
        pending: Vec<ExtensionUiShowParams>,
    ) -> Snapshot {
        Snapshot {
            session_id: session_id.to_string(),
            log_epoch: 1,
            seq,
            commit_seq: Default::default(),
            writer_epoch: 0,
            branch_id: None,
            head: None,
            status: SessionStatus::Idle,
            pause_reason: None,
            resumable: false,
            subsession: None,
            subsessions: Vec::new(),
            active_turn: None,
            active_work: None,
            tasks: Vec::new(),
            info: SessionInfo::default(),
            messages: Vec::new(),
            history_cursor: None,
            pending_interactions: Vec::new(),
            pending_ui_prompt_count: pending.len(),
            pending_extension_ui: pending,
            usage: None,
            extension_states: Vec::new(),
            ui_descriptors: Vec::new(),
            ui_render_descriptors: Vec::new(),
            ui_resources: Vec::new(),
            themes: Vec::new(),
            queued_inputs: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn base_state() -> AppState {
        AppState::from_snapshot(&snapshot_with_pending_ui("session-1", 1, Vec::new()))
            .with_workspace("/work")
    }

    #[test]
    fn from_snapshot_seeds_pending_extension_ui_modal() {
        let snap = snapshot_with_pending_ui(
            "session-1",
            1,
            vec![pending_ui("session-1", "req-1", "Attach")],
        );
        let state = AppState::from_snapshot(&snap);
        assert!(state.pending_extension_ui.contains_key("req-1"));
        assert!(matches!(
            state.modals.top(),
            Some(Modal::ExtensionUi { request_id, .. }) if request_id == "req-1"
        ));
    }

    #[test]
    fn apply_opened_seeds_pending_extension_ui_and_propagates_file_search_cancel() {
        let mut state = base_state();
        state
            .capabilities
            .methods
            .push(loom_app_client::methods::FILES_SEARCH.to_string());
        state
            .capabilities
            .methods
            .push(loom_app_client::methods::FILES_SEARCH_CANCEL.to_string());
        state.composer.set_text("@foo");
        let _ = state.sync_file_search();
        let _ = state
            .file_search
            .on_tick(state.spinner_tick.wrapping_add(10));
        let expected_id = state
            .file_search
            .active_search_id()
            .expect("active search id")
            .to_string();

        let snap = snapshot_with_pending_ui(
            "session-2",
            2,
            vec![pending_ui("session-2", "req-open", "Open")],
        );
        let effects = state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
            session_id: "session-2".to_string(),
            snapshot: Box::new(snap),
            capabilities: ServerCapabilities::default(),
            read_only: false,
            commands: Vec::new(),
            command_diagnostics: Vec::new(),
            models: Vec::new(),
        })));
        assert!(state.pending_extension_ui.contains_key("req-open"));
        assert!(matches!(
            state.modals.top(),
            Some(Modal::ExtensionUi { request_id, .. }) if request_id == "req-open"
        ));
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::FileSearchCancel { search_id } if search_id == &expected_id
            )),
            "expected FileSearchCancel effect, got {effects:?}"
        );
    }

    #[test]
    fn apply_reloaded_seeds_pending_extension_ui_and_propagates_file_search_cancel() {
        let mut state = base_state();
        state
            .capabilities
            .methods
            .push(loom_app_client::methods::FILES_SEARCH.to_string());
        state
            .capabilities
            .methods
            .push(loom_app_client::methods::FILES_SEARCH_CANCEL.to_string());
        state.composer.set_text("@bar");
        let _ = state.sync_file_search();
        let _ = state
            .file_search
            .on_tick(state.spinner_tick.wrapping_add(10));
        let expected_id = state
            .file_search
            .active_search_id()
            .expect("active search id")
            .to_string();

        let snap = snapshot_with_pending_ui(
            "session-1",
            5,
            vec![pending_ui("session-1", "req-reload", "Reload")],
        );
        let effects = state.apply_rpc(RpcOutcome::Reloaded {
            session_id: "session-1".to_string(),
            result: Ok(SessionLoadResult { snapshot: snap }),
        });
        assert!(state.pending_extension_ui.contains_key("req-reload"));
        assert!(matches!(
            state.modals.top(),
            Some(Modal::ExtensionUi { request_id, .. }) if request_id == "req-reload"
        ));
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::FileSearchCancel { search_id } if search_id == &expected_id
            )),
            "expected FileSearchCancel effect, got {effects:?}"
        );
    }

    #[test]
    fn apply_resync_seeds_pending_extension_ui_and_propagates_file_search_cancel() {
        let mut state = base_state();
        state
            .capabilities
            .methods
            .push(loom_app_client::methods::FILES_SEARCH.to_string());
        state
            .capabilities
            .methods
            .push(loom_app_client::methods::FILES_SEARCH_CANCEL.to_string());
        state.composer.set_text("@baz");
        let _ = state.sync_file_search();
        let _ = state
            .file_search
            .on_tick(state.spinner_tick.wrapping_add(10));
        let expected_id = state
            .file_search
            .active_search_id()
            .expect("active search id")
            .to_string();

        let snap = snapshot_with_pending_ui(
            "session-1",
            6,
            vec![pending_ui("session-1", "req-resync", "Resync")],
        );
        let effects = state.apply_resync(&snap);
        assert!(state.pending_extension_ui.contains_key("req-resync"));
        assert!(matches!(
            state.modals.top(),
            Some(Modal::ExtensionUi { request_id, .. }) if request_id == "req-resync"
        ));
        assert!(
            effects.iter().any(|e| matches!(
                e,
                Effect::FileSearchCancel { search_id } if search_id == &expected_id
            )),
            "expected FileSearchCancel effect, got {effects:?}"
        );
    }

    #[test]
    fn modal_cancel_keeps_pending_entry_and_reopens_on_resolve_error() {
        let mut state = base_state();
        let _ = state.apply_extension_ui_show(pending_ui("session-1", "req-cancel", "Confirm"));
        assert!(state.pending_extension_ui.contains_key("req-cancel"));
        assert!(matches!(
            state.modals.top(),
            Some(Modal::ExtensionUi { request_id, .. }) if request_id == "req-cancel"
        ));

        let effects =
            state.handle_term(crate::input::TermInput::Key(crate::input::KeyStroke::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            )));
        assert!(effects.iter().any(|e| matches!(
            e,
            Effect::ExtensionUiResolve {
                request_id,
                action: ExtensionUiAction::Cancelled,
                ..
            } if request_id == "req-cancel"
        )));
        assert!(state.modals.is_empty());
        assert!(
            state.pending_extension_ui.contains_key("req-cancel"),
            "pending_extension_ui must stay tracked until RPC completes"
        );

        state.apply_extension_ui_resolved(
            "session-1".to_string(),
            "req-cancel".to_string(),
            Err(ClientError::Protocol("rpc failed".to_string())),
        );
        assert!(
            matches!(
                state.modals.top(),
                Some(Modal::ExtensionUi {
                    request_id,
                    error: Some(err),
                    ..
                }) if request_id == "req-cancel" && err.contains("rpc failed")
            ),
            "failed cancel must reopen modal for retry"
        );
    }

    #[test]
    fn apply_extension_ui_update_while_cancel_in_flight_reopens_latest_document() {
        let mut state = base_state();
        let _ = state.apply_extension_ui_show(pending_ui("session-1", "req-upd", "V1"));
        let _ = state.handle_term(crate::input::TermInput::Key(crate::input::KeyStroke::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        )));
        assert!(state.modals.is_empty());
        assert!(state.pending_extension_ui["req-upd"].cancelling);

        let v2_doc = UiDocument {
            title: Some("V2".to_string()),
            body: vec![UiNode::Text {
                text: "Updated while cancelling".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        };
        let _ = state.apply_extension_ui_update(ExtensionUiUpdateParams {
            request_id: "req-upd".to_string(),
            document: v2_doc.clone(),
        });

        state.apply_extension_ui_resolved(
            "session-1".to_string(),
            "req-upd".to_string(),
            Err(ClientError::Protocol("cancel failed".to_string())),
        );
        assert!(
            matches!(
                state.modals.top(),
                Some(Modal::ExtensionUi {
                    request_id,
                    document,
                    ..
                }) if request_id == "req-upd" && document == &v2_doc
            ),
            "reopened modal must carry V2 document received while cancel was in flight"
        );
    }
}
