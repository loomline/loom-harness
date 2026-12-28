//! Modal dialog state and the modal stack.

use std::collections::BTreeSet;

use loom_app_client::InteractionKind;
use loom_app_client::{
    ModelSummary, PendingInteraction, PermissionModeDescriptor, SessionListEntry,
    SessionTreeResult, UiDocument,
};

use crate::editor::Composer;

use super::artifact_modal::ArtifactModalState;
use super::board_modal::BoardModalState;
use super::effects::{ForkChoice, SessionTarget};
use super::extension_ui::ExtensionUiControlState;
use super::subsession_modal::SubsessionsModalState;

/// Rows moved by PageUp and PageDown inside scrollable modals.
pub const MODAL_SCROLL_PAGE: usize = 10;
/// Maximum outer width in columns of centered modal dialogs.
pub(crate) const MAX_MODAL_WIDTH: usize = 80;
/// Horizontal columns reserved by a modal frame (borders and padding).
pub(crate) const MODAL_CHROME_WIDTH: usize = 4;

/// Outer width in columns of a centered modal for `viewport_width`.
///
/// Uses up to 80 columns, inset by two columns on each side when the terminal
/// allows it, with a floor of 20 columns and never wider than the viewport.
pub(crate) fn modal_outer_width(viewport_width: usize) -> usize {
    if viewport_width == 0 {
        return 0;
    }
    MAX_MODAL_WIDTH
        .min(viewport_width.saturating_sub(MODAL_CHROME_WIDTH).max(20))
        .min(viewport_width)
}

/// Inner content width in columns for a centered modal at `viewport_width`.
pub(crate) fn modal_content_width(viewport_width: usize) -> usize {
    modal_outer_width(viewport_width)
        .saturating_sub(MODAL_CHROME_WIDTH)
        .max(1)
}

/// Choice highlighted in an approval dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    /// Allow this single tool call.
    Approve,
    /// Allow this tool call and remember the decision.
    ApproveAlways,
    /// Deny the call.
    Deny,
}

impl ApprovalChoice {
    /// Next choice in display order, wrapping around.
    pub fn next(self) -> Self {
        match self {
            Self::Approve => Self::ApproveAlways,
            Self::ApproveAlways => Self::Deny,
            Self::Deny => Self::Approve,
        }
    }

    /// Previous choice in display order, wrapping around.
    pub fn prev(self) -> Self {
        match self {
            Self::Approve => Self::Deny,
            Self::ApproveAlways => Self::Approve,
            Self::Deny => Self::ApproveAlways,
        }
    }
}

/// Choice highlighted in the close-running-tab confirmation modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseTabChoice {
    /// Cancel the active run, then close the tab and unsubscribe when idle.
    CancelRunAndClose,
    /// Close the tab immediately and leave the session running.
    LeaveRunning,
}

impl CloseTabChoice {
    /// Next choice in display order, wrapping around.
    pub fn next(self) -> Self {
        match self {
            Self::CancelRunAndClose => Self::LeaveRunning,
            Self::LeaveRunning => Self::CancelRunAndClose,
        }
    }

    /// Previous choice in display order, wrapping around.
    pub fn prev(self) -> Self {
        match self {
            Self::CancelRunAndClose => Self::LeaveRunning,
            Self::LeaveRunning => Self::CancelRunAndClose,
        }
    }
}

/// Active sub-dialog of the session picker.
#[derive(Debug, Clone)]
pub enum PickerMode {
    /// Browse and filter the session list.
    Browse,
    /// Edit the display name of one session.
    Rename {
        /// Session being renamed.
        session_id: String,
        /// Single-line name editor prefilled with the current name.
        name: Composer,
    },
    /// Ask before deleting one session.
    ConfirmDelete {
        /// Session that would be deleted.
        session_id: String,
    },
}

/// One modal dialog on the modal stack.
///
/// Fields are public so the renderer can read them directly; key and paste
/// handling live in `modal_keys.rs`.
#[derive(Debug, Clone)]
pub enum Modal {
    /// Tool-call approval prompt for a pending interaction.
    Approval {
        /// Pending interaction being resolved.
        interaction: PendingInteraction,
        /// Currently highlighted choice.
        selected: ApprovalChoice,
        /// Optional deny-with-feedback editor when active.
        feedback: Option<Composer>,
        /// Top visual line offset for scrolling long tool arguments.
        scroll: usize,
        /// Cached pretty-printed and wrapped argument lines keyed by wrap width.
        cached_args: Option<(usize, Vec<String>)>,
    },
    /// Free-form question prompt for a pending user-input interaction.
    AskUser {
        /// Pending interaction being resolved; its prompt and optional
        /// selectable choices are in `InteractionKind::UserInput`.
        interaction: PendingInteraction,
        /// Multiline answer editor.
        composer: Composer,
        /// Highlighted choice when the interaction carries options; `None`
        /// means free-text editing.
        selected_option: Option<usize>,
    },
    /// Session list with filter, resume, rename, delete, and new-session
    /// actions.
    SessionPicker {
        /// Entries loaded from `session/list`; empty while loading.
        entries: Vec<SessionListEntry>,
        /// Filter editor text; matches name and id substrings.
        filter: Composer,
        /// Index into the filtered entry list.
        selected: usize,
        /// Active sub-dialog.
        mode: PickerMode,
        /// Current session id, marked in the list and not resumed on Enter.
        current_session: Option<String>,
    },
    /// Model selector with a filter editor.
    ModelPicker {
        /// Available models.
        models: Vec<ModelSummary>,
        /// Index into the filtered model list.
        selected: usize,
        /// Filter editor text; matches id and provider substrings.
        filter: Composer,
        /// Current model id, marked in the list.
        current: Option<String>,
        /// Current provider id paired with `current`, when reported by the server.
        current_provider: Option<String>,
    },
    /// Thinking-level selector.
    ThinkingPicker {
        /// Current thinking level, marked in the list.
        current: Option<String>,
        /// Index into `options`.
        selected: usize,
        /// Host-supplied thinking level options.
        options: Vec<String>,
    },
    /// Permission-mode selector.
    PermissionModePicker {
        /// Selectable permission mode names.
        modes: Vec<String>,
        /// Optional UI descriptors keyed by mode id.
        descriptors: Vec<PermissionModeDescriptor>,
        /// Current mode, marked in the list.
        current: Option<String>,
        /// Index into `modes`.
        selected: usize,
        /// Pending confirmation index for a high-risk mode switch.
        confirming: Option<usize>,
    },
    /// Fork-point selector.
    ForkPicker {
        /// Choices including the trailing current-leaf entry.
        choices: Vec<ForkChoice>,
        /// Index into `choices`.
        selected: usize,
    },
    /// Session entry-tree picker for switching leaves and forking branches.
    TreePicker {
        /// Tree loaded from `session/tree`; `None` while loading.
        tree: Option<SessionTreeResult>,
        /// Index into the visible rows produced by `flatten_tree`.
        selected: usize,
        /// Ids of nodes whose children are hidden.
        collapsed: BTreeSet<String>,
        /// Load error shown in the dialog while leaving it open.
        error: Option<String>,
    },
    /// Scrollable information dialog used for help and usage reports.
    Info {
        /// Dialog title.
        title: String,
        /// Dialog body text.
        body: String,
        /// Top line offset.
        scroll: usize,
    },
    /// Confirmation shown when closing a tab with a running or compacting
    /// session.
    CloseTabConfirm {
        /// Currently highlighted close choice.
        selected: CloseTabChoice,
    },
    /// Generic subsession inspector modal backing
    /// `CommandActionKind::InspectSubsessions`.
    Subsessions(SubsessionsModalState),
    /// Generic shared board modal backing `CommandActionKind::InspectBoard`.
    Board(BoardModalState),
    /// Generic named artifact inspector modal backing
    /// `CommandActionKind::InspectArtifacts`.
    Artifacts(ArtifactModalState),
    /// Interactive custom UI document from an extension.
    ExtensionUi {
        /// Server-issued request identifier used to resolve the request.
        request_id: String,
        /// Session that owns the request; resolution effects carry this id.
        session_id: String,
        /// Extension that declared the document.
        extension: String,
        /// Extension generation that produced the request.
        generation: u64,
        /// Latest declarative document delivered by show or update.
        document: UiDocument,
        /// Interactive control state in document order.
        controls: Vec<ExtensionUiControlState>,
        /// Index into `controls` for the focused control.
        focus: usize,
        /// Top content line offset.
        scroll: usize,
        /// Keep the focused control within the visible window on render.
        follow_focus: bool,
        /// True while a non-cancel resolve RPC is in flight.
        submitting: bool,
        /// Inline error from the latest failed submit attempt, if any.
        error: Option<String>,
    },
}

impl Modal {
    /// Pending interaction carried by approval and user-input modals.
    pub fn interaction(&self) -> Option<&PendingInteraction> {
        match self {
            Self::Approval { interaction, .. } | Self::AskUser { interaction, .. } => {
                Some(interaction)
            }
            _ => None,
        }
    }

    /// Replace the pending interaction carried by approval and user-input
    /// modals, invalidating any cached approval formatting.
    pub(crate) fn replace_interaction(&mut self, next: PendingInteraction) {
        match self {
            Self::Approval {
                interaction,
                cached_args,
                ..
            } => {
                *interaction = next;
                *cached_args = None;
            }
            Self::AskUser { interaction, .. } => {
                *interaction = next;
            }
            _ => {}
        }
    }
}

/// True when `Always allow` should be offered and accepted for `interaction`.
pub(crate) fn allow_always_enabled(
    interaction: &PendingInteraction,
    approval_recorder: bool,
) -> bool {
    if !approval_recorder || super::subsessions::is_child_approval(interaction) {
        return false;
    }
    if interaction.scope_options.is_empty() {
        return true;
    }
    interaction.scope_options.iter().any(|scope| {
        matches!(
            scope,
            loom_app_client::GrantScope::Persistent { .. }
                | loom_app_client::GrantScope::RuleAmendment { .. }
        )
    })
}

/// Maximum pretty-printed JSON byte length formatted for an approval dialog.
const MAX_APPROVAL_ARGS_BYTES: usize = 64 * 1024;

/// `io::Write` sink that stops serialization immediately once `limit` bytes
/// have been accepted so oversized payloads never allocate an unbounded buffer.
struct BoundedStringWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedStringWriter {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            truncated: false,
        }
    }

    fn finish(self) -> (String, bool) {
        let text = match String::from_utf8(self.buf) {
            Ok(s) => s,
            Err(err) => {
                let valid_up_to = err.utf8_error().valid_up_to();
                let mut bytes = err.into_bytes();
                bytes.truncate(valid_up_to);
                String::from_utf8(bytes).expect("truncated at valid UTF-8 boundary")
            }
        };
        (text, self.truncated)
    }
}

impl std::io::Write for BoundedStringWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("approval arguments truncated"));
        }
        let remaining = self.limit - self.buf.len();
        if data.len() > remaining {
            self.buf.extend_from_slice(&data[..remaining]);
            self.truncated = true;
            return Err(std::io::Error::other("approval arguments truncated"));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Format tool approval arguments for human review wrapped to `width` columns.
///
/// Common structured argument shapes (shell command, single/multi edit diffs,
/// and raw text/plan payloads) are rendered directly without JSON escaping so
/// reviewers can see the target path and changes immediately. Unrecognized
/// shapes fall back to bounded pretty-printed JSON.
pub(crate) fn format_approval_arg_lines(
    interaction: &PendingInteraction,
    width: usize,
) -> Vec<String> {
    let InteractionKind::ToolApproval { arguments, .. } = &interaction.kind else {
        return Vec::new();
    };
    let wrap_width = width.max(1);
    if let Some(lines) = format_structured_approval_args(arguments) {
        let mut writer = BoundedStringWriter::new(MAX_APPROVAL_ARGS_BYTES);
        for (i, line) in lines.iter().enumerate() {
            if i > 0 {
                let _ = std::io::Write::write_all(&mut writer, b"\n");
            }
            let _ = std::io::Write::write_all(&mut writer, line.as_bytes());
            if writer.truncated {
                break;
            }
        }
        let (bounded, truncated) = writer.finish();
        let mut rows = Vec::new();
        for line in bounded.lines() {
            rows.extend(crate::width::wrap_text(
                &crate::width::sanitize_text(line),
                wrap_width,
            ));
        }
        if truncated {
            rows.push("... (arguments truncated)".to_string());
        }
        return rows;
    }
    let mut writer = BoundedStringWriter::new(MAX_APPROVAL_ARGS_BYTES);
    let result = serde_json::to_writer_pretty(&mut writer, arguments);
    let (pretty, truncated) = if result.is_err() && !writer.truncated {
        ("null".to_string(), false)
    } else {
        writer.finish()
    };
    let mut rows = Vec::new();
    for line in pretty.lines() {
        rows.extend(crate::width::wrap_text(
            &crate::width::sanitize_text(line),
            wrap_width,
        ));
    }
    if truncated {
        rows.push("... (arguments truncated)".to_string());
    }
    rows
}

fn format_structured_approval_args(arguments: &serde_json::Value) -> Option<Vec<String>> {
    let obj = arguments.as_object()?;
    if obj.contains_key("command") {
        let command = obj.get("command").and_then(serde_json::Value::as_str)?;
        let only_known = obj
            .keys()
            .all(|k| matches!(k.as_str(), "command" | "workdir"));
        if !only_known {
            return None;
        }
        let workdir = match obj.get("workdir") {
            None => None,
            Some(v) => Some(v.as_str()?),
        };
        let mut out = Vec::new();
        if let Some(w) = workdir.filter(|w| !w.trim().is_empty()) {
            out.push(format!("workdir: {w}"));
        }
        for (i, line) in command.lines().enumerate() {
            if i == 0 {
                out.push(format!("$ {line}"));
            } else {
                out.push(format!("  {line}"));
            }
        }
        if command.is_empty() {
            out.push("$".to_string());
        }
        return Some(out);
    }

    if let Some(edits_val) = obj.get("edits") {
        let only_known = obj.keys().all(|k| matches!(k.as_str(), "path" | "edits"));
        if !only_known {
            return None;
        }
        let path = match obj.get("path") {
            None => None,
            Some(v) => Some(v.as_str()?),
        };
        let edits = edits_val.as_array()?;
        if edits.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        if let Some(p) = path {
            out.push(format!("path: {p}"));
        }
        for (idx, edit) in edits.iter().enumerate() {
            let item = edit.as_object()?;
            let item_known = item.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "old_string" | "old_text" | "new_string" | "new_text"
                )
            });
            if !item_known {
                return None;
            }
            if item.contains_key("old_string") && item.contains_key("old_text") {
                return None;
            }
            if item.contains_key("new_string") && item.contains_key("new_text") {
                return None;
            }
            let old = match item.get("old_string").or_else(|| item.get("old_text")) {
                None => None,
                Some(v) => Some(v.as_str()?),
            };
            let new = match item.get("new_string").or_else(|| item.get("new_text")) {
                None => None,
                Some(v) => Some(v.as_str()?),
            };
            if old.is_none() && new.is_none() {
                return None;
            }
            if idx > 0 {
                out.push("---".to_string());
            }
            if let Some(old) = old {
                for line in old.lines() {
                    out.push(format!("-{line}"));
                }
            }
            if let Some(new) = new {
                for line in new.lines() {
                    out.push(format!("+{line}"));
                }
            }
        }
        return Some(out);
    }

    if obj.contains_key("old_string")
        || obj.contains_key("old_text")
        || obj.contains_key("new_string")
        || obj.contains_key("new_text")
    {
        let only_known = obj.keys().all(|k| {
            matches!(
                k.as_str(),
                "path" | "old_string" | "old_text" | "new_string" | "new_text"
            )
        });
        if !only_known {
            return None;
        }
        if obj.contains_key("old_string") && obj.contains_key("old_text") {
            return None;
        }
        if obj.contains_key("new_string") && obj.contains_key("new_text") {
            return None;
        }
        let path = match obj.get("path") {
            None => None,
            Some(v) => Some(v.as_str()?),
        };
        let old = match obj.get("old_string").or_else(|| obj.get("old_text")) {
            None => None,
            Some(v) => Some(v.as_str()?),
        };
        let new = match obj.get("new_string").or_else(|| obj.get("new_text")) {
            None => None,
            Some(v) => Some(v.as_str()?),
        };
        let mut out = Vec::new();
        if let Some(p) = path {
            out.push(format!("path: {p}"));
        }
        if let Some(old) = old {
            for line in old.lines() {
                out.push(format!("-{line}"));
            }
        }
        if let Some(new) = new {
            for line in new.lines() {
                out.push(format!("+{line}"));
            }
        }
        return Some(out);
    }

    if obj.contains_key("plan") || obj.contains_key("content") {
        let only_known = obj
            .keys()
            .all(|k| matches!(k.as_str(), "path" | "plan" | "content"));
        if !only_known {
            return None;
        }
        if obj.contains_key("plan") && obj.contains_key("content") {
            return None;
        }
        let path = match obj.get("path") {
            None => None,
            Some(v) => Some(v.as_str()?),
        };
        let text = obj
            .get("plan")
            .or_else(|| obj.get("content"))
            .and_then(serde_json::Value::as_str)?;
        if text.is_empty() && path.is_none() {
            return None;
        }
        let mut out = Vec::new();
        if let Some(p) = path {
            out.push(format!("path: {p}"));
        }
        out.extend(text.lines().map(str::to_string));
        return Some(out);
    }

    None
}

/// Reuse cached wrapped approval argument lines when `width` matches.
pub(crate) fn cached_approval_arg_lines<'a>(
    interaction: &PendingInteraction,
    width: usize,
    cache: &'a mut Option<(usize, Vec<String>)>,
) -> &'a [String] {
    let wrap_width = width.max(1);
    let needs_rebuild = !matches!(cache, Some((cached_width, _)) if *cached_width == wrap_width);
    if needs_rebuild {
        *cache = Some((
            wrap_width,
            format_approval_arg_lines(interaction, wrap_width),
        ));
    }
    &cache.as_ref().expect("populated above").1
}

/// Build the modal shown for one pending interaction.
pub fn modal_for_interaction(interaction: &PendingInteraction) -> Modal {
    match &interaction.kind {
        InteractionKind::ToolApproval { .. } => Modal::Approval {
            interaction: interaction.clone(),
            selected: ApprovalChoice::Approve,
            feedback: None,
            scroll: 0,
            cached_args: None,
        },
        InteractionKind::UserInput { options, .. } => Modal::AskUser {
            interaction: interaction.clone(),
            composer: Composer::new(),
            selected_option: (!options.is_empty()).then_some(0),
        },
    }
}

/// Stack of open modals; the last element is the topmost dialog.
#[derive(Debug, Clone, Default)]
pub struct ModalStack {
    modals: Vec<Modal>,
}

impl ModalStack {
    /// Create an empty modal stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether any modal is open.
    pub fn is_empty(&self) -> bool {
        self.modals.is_empty()
    }

    /// Number of open modals.
    pub fn len(&self) -> usize {
        self.modals.len()
    }

    /// Push a modal on top of the stack.
    pub fn push(&mut self, modal: Modal) {
        self.modals.push(modal);
    }

    /// Pop the topmost modal.
    pub fn pop(&mut self) -> Option<Modal> {
        self.modals.pop()
    }

    /// Borrow the topmost modal.
    pub fn top(&self) -> Option<&Modal> {
        self.modals.last()
    }

    /// Mutably borrow the topmost modal.
    pub fn top_mut(&mut self) -> Option<&mut Modal> {
        self.modals.last_mut()
    }

    /// All modals from bottom to top.
    pub fn as_slice(&self) -> &[Modal] {
        &self.modals
    }

    /// Iterate from bottom to top.
    pub fn iter(&self) -> impl Iterator<Item = &Modal> {
        self.modals.iter()
    }

    /// Mutably iterate from bottom to top.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Modal> {
        self.modals.iter_mut()
    }

    /// Remove all modals.
    pub fn clear(&mut self) {
        self.modals.clear();
    }

    /// Keep only modals for which `keep` returns true.
    pub fn retain(&mut self, keep: impl FnMut(&Modal) -> bool) {
        self.modals.retain(keep);
    }

    /// Whether a modal is open for the given interaction id.
    pub fn has_interaction(&self, interaction_id: &str) -> bool {
        self.modals
            .iter()
            .any(|modal| modal.interaction().is_some_and(|i| i.id == interaction_id))
    }

    /// Remove any modal bound to the given interaction id.
    pub fn remove_interaction(&mut self, interaction_id: &str) {
        self.modals.retain(|modal| {
            modal
                .interaction()
                .is_none_or(|interaction| interaction.id != interaction_id)
        });
    }

    /// Active interaction id on the modal stack (topmost first).
    pub(crate) fn active_interaction_id(&self) -> Option<&str> {
        self.modals.iter().rev().find_map(|modal| {
            modal
                .interaction()
                .map(|interaction| interaction.id.as_str())
        })
    }

    /// Mutably borrow the modal bound to the given interaction id.
    pub(crate) fn interaction_modal_mut(&mut self, interaction_id: &str) -> Option<&mut Modal> {
        self.modals.iter_mut().find(|modal| {
            modal
                .interaction()
                .is_some_and(|interaction| interaction.id == interaction_id)
        })
    }

    /// Whether an extension UI modal is open for the given request id.
    pub fn has_extension_ui(&self, request_id: &str) -> bool {
        self.modals.iter().any(|modal| {
            matches!(
                modal,
                Modal::ExtensionUi { request_id: id, .. } if id == request_id
            )
        })
    }

    /// Mutably borrow the extension UI modal for the given request id.
    pub(crate) fn extension_ui_mut(&mut self, request_id: &str) -> Option<&mut Modal> {
        self.modals.iter_mut().find(|modal| {
            matches!(
                modal,
                Modal::ExtensionUi { request_id: id, .. } if id == request_id
            )
        })
    }

    /// Remove any modal bound to the given extension UI request id.
    pub fn remove_extension_ui(&mut self, request_id: &str) {
        self.modals.retain(|modal| {
            !matches!(
                modal,
                Modal::ExtensionUi { request_id: id, .. } if id == request_id
            )
        });
    }
}

/// Filter session entries by case-insensitive name or id substring.
pub fn filter_sessions(entries: &[SessionListEntry], query: &str) -> Vec<SessionListEntry> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return entries.to_vec();
    }
    entries
        .iter()
        .filter(|entry| {
            entry.session_id.to_lowercase().contains(&needle)
                || entry
                    .name
                    .as_deref()
                    .is_some_and(|name| name.to_lowercase().contains(&needle))
        })
        .cloned()
        .collect()
}

/// Filter models by case-insensitive id or provider substring.
pub fn filter_models(models: &[ModelSummary], query: &str) -> Vec<ModelSummary> {
    let needle = query.to_lowercase();
    if needle.is_empty() {
        return models.to_vec();
    }
    models
        .iter()
        .filter(|model| {
            model.id.to_lowercase().contains(&needle)
                || model.provider.to_lowercase().contains(&needle)
        })
        .cloned()
        .collect()
}

/// Returns true when `model` matches the active `(current, current_provider)`.
/// When `current_provider` is present, both id and provider must match so
/// identical model ids from different providers never collide.
pub fn model_matches_current(
    model: &ModelSummary,
    current: Option<&str>,
    current_provider: Option<&str>,
) -> bool {
    current == Some(model.id.as_str())
        && match current_provider {
            Some(provider) => model.provider == provider,
            None => true,
        }
}

/// Session target for the session picker's new-session shortcut.
pub(crate) fn new_session_target() -> SessionTarget {
    SessionTarget::New { model: None }
}
